/* 1:1 dual-mode New / Edit Connection Modal (Host/Terminal + 57 DB engines + SSH/Proxy transport) */
import { useState, useRef, useEffect, useMemo } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn, IconBtn, Segmented, Toggle, ConnGlyph } from '../atoms'
import { useData } from '../../state/DataContext'
import type { AuthMethod, SshConnectArgs, SshTestResult } from '../../services/ssh'
import { sshTest, serialListPorts } from '../../services/ssh'
import { isServer, isTauri } from '../../services/transport'
import {
  dbConnect,
  testConnection,
  testTransport,
  dbConnectArgsFromProfile,
  dbErrMsg,
  parseDbError,
  type DbTransportConfig,
  type TransportTestResult,
} from '../../services/db'
import { isNativeFileDatabase } from '../../services/dbConnectionPolicy'
import { enginesByGroup, findEngine, matchEngineId } from '../../services/dbEngines'
import { parseConnectionUri } from '../../services/connectionUri'
import {
  jdbcDriverStatus,
  downloadJdbcDriver,
  openJdbcDriversDir,
  importJdbcDriver,
  JDBC_DOWNLOADABLE,
  type JdbcDriverStatus,
} from '../../services/jdbcDrivers'
import { dbLogo } from '../../services/logos'
import { saveProfile, loadProfiles } from '../../state/connections'
import type { ConnectionProfile, JumpProfile } from '../../state/connections'
import {
  saveDbConnection,
  setActiveDbConnection,
  listActiveDbConnections,
  generateProfileId,
} from '../../state/dbConnections'
import type { DbProfile } from '../../state/dbConnections'
import {
  buildRuntimeTransportConfig,
  buildTransportRoutePreview,
  sanitizeTunnelProfile,
  type DbTransportMode,
  type DbTunnelProfile,
  type SshTunnelSource,
} from '../../state/dbTunnelProfiles'
import { useGroups } from '../../state/groups'
import { ConnectingOverlay } from './ConnectingOverlay'
import { ImportConnectionsModal } from './ImportConnectionsModal'

// ---- Prop types ----

export type DbModalTab = 'basic' | 'transport' | 'ssl' | 'safety'

export interface NewConnectionModalProps {
  onClose: () => void
  /** Default connection kind, derived from the sidebar's active filter tab. */
  initialKind?: 'host' | 'db'
  /** Optional starting DB sub-tab (e.g. 'transport' when launched from Explorer footer). */
  initialTab?: DbModalTab
  /** ORCH: emit a live connect request for a HOST/SSH connection. */
  onConnect?: (args: SshConnectArgs, display: { name: string; profileId?: string }) => void
  /** Open a non-SSH terminal (local/serial/telnet/mosh) instead of starting an SSH session. */
  onOpenTerminal?: (desc: {
    proto: 'local' | 'serial' | 'telnet' | 'mosh'
    name: string
    host?: string
    port?: number
    user?: string
    serialPort?: string
    baud?: number
  }) => void
  /** Save a VNC connection (reusable sidebar record) and open the embedded VNC session. */
  onSaveVnc?: (desc: { name: string; host: string; port: number; password: string; group: string }) => void
  /** Save an RDP connection (reusable sidebar record) and launch the system RDP client. */
  onSaveRdp?: (desc: { name: string; host: string; port: number; user: string; group: string }) => void
  /** Called on a successful live DB connect (Tauri/Server) with the saved profile. */
  onConnected?: (profile: DbProfile, secret?: string) => void
  /** Optional reconnect callback offered when editing an already-active DB connection. */
  onReconnectDb?: (profile: DbProfile, secret?: string, runtimeTransport?: DbTransportConfig) => void
  /** When set, the modal opens in EDIT mode pre-filled with this profile. */
  editProfile?: ConnectionProfile | DbProfile
  /** Called after a successful save in edit mode (App uses it to refresh lists). */
  onSaved?: () => void
  /** Whether successful connections can persist their primary secret in an encrypted vault. */
  credentialStorageEnabled?: boolean
  /** Opens Settings → Security so local identity verification can be enabled. */
  onOpenSecuritySettings?: () => void
  /** Temporarily hide without unmounting, preserving the draft while Settings is open. */
  hidden?: boolean
}

function isDbProfile(p: ConnectionProfile | DbProfile | undefined): p is DbProfile {
  return !!p && 'dbType' in p
}

interface FieldProps {
  label: string
  value: string
  placeholder?: string
  w?: number
  mono?: boolean
  type?: string
  onChange?: (v: string) => void
  numeric?: boolean
  inputRef?: React.Ref<HTMLInputElement>
  onInput?: React.FormEventHandler<HTMLInputElement>
}

interface TextAreaProps {
  label: string
  placeholder?: string
  value?: string
  defaultValue?: string
  onChange?: (v: string) => void
  inputRef?: React.Ref<HTMLTextAreaElement>
}

function Field({ label, value, onChange, placeholder, w, mono, type, numeric, inputRef, onInput }: FieldProps) {
  const controlled = typeof onChange === 'function'
  return (
    <label className="col" style={{ gap: 5, flex: w || 1 }}>
      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{label}</span>
      <input
        {...(controlled
          ? {
              value,
              onChange: (e: React.ChangeEvent<HTMLInputElement>) =>
                onChange!(numeric ? e.target.value.replace(/\D/g, '') : e.target.value),
            }
          : { ref: inputRef, defaultValue: value, onInput })}
        placeholder={placeholder}
        {...(numeric ? { inputMode: 'numeric' as const } : {})}
        type={type ?? 'text'}
        className={mono ? 'mono' : ''}
        style={{
          height: 36,
          padding: '0 12px',
          borderRadius: 10,
          border: '1px solid var(--border-hairline-alt)',
          backgroundColor: 'var(--surface-sunken)',
          fontSize: 13,
          color: 'var(--text-primary)',
          outline: 'none',
        }}
      />
    </label>
  )
}

function TextAreaField({ label, placeholder, value, defaultValue, onChange, inputRef }: TextAreaProps) {
  const controlled = typeof onChange === 'function'
  return (
    <label className="col" style={{ gap: 5 }}>
      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{label}</span>
      <textarea
        {...(controlled
          ? { value: value ?? '', onChange: (e: React.ChangeEvent<HTMLTextAreaElement>) => onChange!(e.target.value) }
          : { ref: inputRef, defaultValue: defaultValue ?? value ?? '' })}
        placeholder={placeholder}
        rows={2}
        style={{
          minHeight: 68,
          padding: '9px 12px',
          borderRadius: 10,
          border: '1px solid var(--border-hairline-alt)',
          backgroundColor: 'var(--surface-sunken)',
          fontSize: 13,
          lineHeight: 1.45,
          color: 'var(--text-primary)',
          outline: 'none',
          resize: 'vertical',
        }}
      />
    </label>
  )
}

function EngineGlyph({ id, short, color }: { id: string; short: string; color: string }) {
  const logo = dbLogo(id)
  return (
    <span className="engine-glyph">
      {logo
        ? <img src={logo} alt={short} style={{ width: 16, height: 16, objectFit: 'contain' }} />
        : <span className="mono" style={{ fontSize: 9, fontWeight: 700, color }}>{short}</span>}
    </span>
  )
}

function shortVersion(v: string): string {
  if (!v) return ''
  const firstLine = v.split('\n')[0].trim()
  const m = firstLine.match(/^([A-Za-z][A-Za-z ]*?\s*v?[\d][\d.]*)/)
  return (m ? m[1] : firstLine).trim()
}

// ---- Component ----

export function NewConnectionModal({
  onClose,
  initialKind = 'db',
  initialTab = 'basic',
  onConnect,
  onOpenTerminal,
  onSaveVnc,
  onSaveRdp,
  onConnected,
  onReconnectDb,
  editProfile,
  onSaved,
  credentialStorageEnabled = true,
  onOpenSecuritySettings,
  hidden = false,
}: NewConnectionModalProps) {
  const D = useData()
  const { t } = useTranslation()
  const webMode = isServer()
  const isEdit = !!editProfile
  const editDb = isDbProfile(editProfile)
  const editHost: ConnectionProfile | undefined = isEdit && !editDb ? (editProfile as ConnectionProfile) : undefined
  const editDbProfile: DbProfile | undefined = editDb ? (editProfile as DbProfile) : undefined

  const isEditedDbActive = useMemo(
    () => (editDbProfile ? listActiveDbConnections().some(a => a.profileId === editDbProfile.id) : false),
    [editDbProfile],
  )

  // Uncontrolled SSH/host field refs (preserve focus across re-renders).
  const nameRef = useRef<HTMLInputElement>(null)
  const hostRef = useRef<HTMLInputElement>(null)
  const portRef = useRef<HTMLInputElement>(null)
  const serialPortRef = useRef<HTMLInputElement>(null)
  const userRef = useRef<HTMLInputElement>(null)
  const notesRef = useRef<HTMLTextAreaElement>(null)

  const ALL_PROTOS = [
    { id: 'ssh', label: 'SSH' }, { id: 'mosh', label: 'Mosh' },
    { id: 'telnet', label: 'Telnet' }, { id: 'serial', label: 'Serial' },
    { id: 'vnc', label: 'VNC' }, { id: 'rdp', label: 'RDP' },
    { id: 'local', label: t('modals.protoLocal') },
  ]
  const PROTOS = webMode ? ALL_PROTOS.filter(p => !['rdp', 'local', 'serial'].includes(p.id)) : ALL_PROTOS

  const [kind, setKind] = useState<string>(isEdit ? (editDb ? 'db' : 'host') : initialKind)
  const initialEngine =
    editDbProfile?.engineId
    ?? matchEngineId(editDbProfile?.dbType, editDbProfile?.driverProfile)
    ?? 'postgres'
  const [engine, setEngine] = useState<string>(initialEngine)
  const currentEngine = findEngine(engine)
  const isJdbc = currentEngine?.dbType === 'jdbc'
  const isFileDb = isNativeFileDatabase(currentEngine?.dbType)
  const jdbcProfile = currentEngine?.driverProfile

  // 4 transparent DB sub-tabs: basic | transport | ssl | safety
  const [dbTab, setDbTab] = useState<DbModalTab>(() => {
    if (isNativeFileDatabase(findEngine(initialEngine)?.dbType) && (initialTab === 'transport' || initialTab === 'ssl')) {
      return 'basic'
    }
    return initialTab
  })
  useEffect(() => {
    if (isFileDb && (dbTab === 'transport' || dbTab === 'ssl')) {
      setDbTab('basic')
    }
  }, [isFileDb, dbTab])

  const [driverStatus, setDriverStatus] = useState<JdbcDriverStatus | null>(null)
  const [driverBusy, setDriverBusy] = useState(false)
  const [driverErr, setDriverErr] = useState<string | null>(null)
  const [engineOpen, setEngineOpen] = useState(false)
  const [engineSearch, setEngineSearch] = useState('')
  const engineRef = useRef<HTMLDivElement>(null)
  const [proto, setProto] = useState<string>(editHost?.proto ?? 'ssh')
  const [baud, setBaud] = useState(editHost?.baud ? String(editHost.baud) : '115200')
  const [serialPorts, setSerialPorts] = useState<string[]>([])
  useEffect(() => {
    if (proto === 'serial') serialListPorts().then(setSerialPorts).catch(() => { /* none */ })
  }, [proto])
  useEffect(() => {
    if (kind !== 'host' || isEdit) return
    const defs: Record<string, string> = { ssh: '22', mosh: '22', telnet: '23', vnc: '5900', rdp: '3389' }
    const d = defs[proto]
    if (d && portRef.current) portRef.current.value = d
  }, [proto, kind, isEdit])

  // ---- Host SSH auth / ProxyJump state ----
  const [authMethod, setAuthMethod] = useState<AuthMethod['method']>(editHost?.auth.method ?? 'password')
  const [keyPath, setKeyPath] = useState(editHost?.auth.method === 'keyFile' ? editHost.auth.path : '')
  const [secret, setSecret] = useState('')
  const [secondFactor, setSecondFactor] = useState('')
  const [hostJumpOn, setHostJumpOn] = useState(isEdit ? !!editHost?.jump : false)
  const jumpHostRef = useRef<HTMLInputElement>(null)
  const jumpPortRef = useRef<HTMLInputElement>(null)
  const jumpUserRef = useRef<HTMLInputElement>(null)
  const [jumpAuthMethod, setJumpAuthMethod] = useState<AuthMethod['method']>(
    editHost?.jump?.auth.method ?? 'password',
  )
  const [jumpKeyPath, setJumpKeyPath] = useState(
    editHost?.jump?.auth.method === 'keyFile' ? editHost.jump.auth.path : '',
  )
  const [jumpSecret, setJumpSecret] = useState('')
  const [jumpHostPreview, setJumpHostPreview] = useState(editHost?.jump?.host ?? '')
  const [targetHostPreview, setTargetHostPreview] = useState(editHost?.host ?? '')

  const [testing, setTesting] = useState(false)
  const [testResult, setTestResult] = useState<SshTestResult | null>(null)
  const [canTest, setCanTest] = useState(editHost ? !!editHost.host && !!editHost.user : false)
  const recomputeCanTest = () => {
    setTargetHostPreview((hostRef.current?.value || '').trim())
    setCanTest(!!(hostRef.current?.value || '').trim() && !!(userRef.current?.value || '').trim())
    setTestResult(null)
  }
  const sshCanTest = canTest && (authMethod !== 'keyFile' || keyPath.trim().length > 0)

  useEffect(() => {
    setTestResult(null)
  }, [authMethod, keyPath, secret, secondFactor, hostJumpOn, jumpAuthMethod, jumpKeyPath, jumpSecret])

  async function pickKeyFile(onPick: (path: string) => void) {
    if (!isTauri()) return
    try {
      const { open } = await import('@tauri-apps/plugin-dialog')
      const picked = await open({ multiple: false, title: t('modals.chooseKeyFileTitle') })
      const path = Array.isArray(picked) ? picked[0] : picked
      if (typeof path === 'string' && path) onPick(path)
    } catch { /* user cancelled or dialog unavailable */ }
  }

  const groups = useGroups()
  const [group, setGroup] = useState<string>(
    (isEdit ? (editDb ? editDbProfile?.group : editHost?.group) : '') ?? '',
  )

  // Real saved Vault SSH host profiles for DB SSH-tunnel reuse
  const vaultSshProfiles = useMemo<ConnectionProfile[]>(() => {
    const saved = loadProfiles().filter(p => (!p.proto || p.proto === 'ssh') && !!p.host)
    return saved
  }, [])

  // ---- DB form state (zero demo prefill in create mode) ----
  const [dbName, setDbName] = useState(editDbProfile?.name ?? '')
  const [dbHost, setDbHost] = useState(editDbProfile?.host ?? '')
  const [dbPort, setDbPort] = useState(editDbProfile ? String(editDbProfile.port) : '5432')
  const [dbUser, setDbUser] = useState(editDbProfile?.user ?? '')
  const [dbDatabase, setDbDatabase] = useState(editDbProfile?.database ?? '')
  const [dbNotes, setDbNotes] = useState(editDbProfile?.notes ?? '')
  const [dbOptions, setDbOptions] = useState(editDbProfile?.options ?? '')
  const [dbSsl, setDbSsl] = useState(editDbProfile?.ssl ?? false)
  const [dbSslMode, setDbSslMode] = useState<string>(
    editDbProfile?.sslMode ?? (editDbProfile?.ssl ? 'require' : 'verify-full'),
  )
  const [dbCaCertPath, setDbCaCertPath] = useState(editDbProfile?.caCertPath ?? '')
  const [dbClientCertPath, setDbClientCertPath] = useState(editDbProfile?.clientCertPath ?? '')
  const [dbClientKeyPath, setDbClientKeyPath] = useState(editDbProfile?.clientKeyPath ?? '')
  const [dbSslNoVerify, setDbSslNoVerify] = useState(editDbProfile?.sslRejectUnauthorized === false)
  const [dbIsProduction, setDbIsProduction] = useState(editDbProfile?.isProduction ?? false)
  const [dbReadOnly, setDbReadOnly] = useState(editDbProfile?.readOnly ?? false)
  const [dbWatermark, setDbWatermark] = useState(
    editDbProfile?.watermark ?? editDbProfile?.isProduction ?? false,
  )
  const [dbSavePassword, setDbSavePassword] = useState(editDbProfile?.savePassword !== false)
  const [dbConnectTimeout, setDbConnectTimeout] = useState(
    editDbProfile?.connectTimeoutSecs ? String(editDbProfile.connectTimeoutSecs) : '',
  )
  const [dbQueryTimeout, setDbQueryTimeout] = useState(
    editDbProfile?.queryTimeoutSecs ? String(editDbProfile.queryTimeoutSecs) : '',
  )
  const [dbWriteTimeout, setDbWriteTimeout] = useState(
    editDbProfile?.writeTimeoutSecs ? String(editDbProfile.writeTimeoutSecs) : '',
  )
  const [dbManualTxTimeout, setDbManualTxTimeout] = useState(
    editDbProfile?.manualTransactionTimeoutSecs ? String(editDbProfile.manualTransactionTimeoutSecs) : '',
  )
  const [dbIdleDisconnect, setDbIdleDisconnect] = useState(
    editDbProfile?.idleDisconnectSecs ? String(editDbProfile.idleDisconnectSecs) : '',
  )
  const [dbKeepaliveInterval, setDbKeepaliveInterval] = useState(
    editDbProfile?.keepaliveIntervalSecs ? String(editDbProfile.keepaliveIntervalSecs) : '',
  )
  const [dbProdDatabases, setDbProdDatabases] = useState(
    (editDbProfile?.productionDatabases ?? []).join(', '),
  )
  const [dbVisiblePatterns, setDbVisiblePatterns] = useState(
    (editDbProfile?.visibleDatabasePatterns ?? []).join(', '),
  )
  const [dbInitScript, setDbInitScript] = useState(editDbProfile?.initScript ?? '')
  const [dbCustomJdbcUrl, setDbCustomJdbcUrl] = useState(editDbProfile?.customJdbcUrl ?? '')
  const [dbCustomJdbcClass, setDbCustomJdbcClass] = useState(editDbProfile?.customJdbcClass ?? '')
  const [dbCustomJdbcJars, setDbCustomJdbcJars] = useState(
    (editDbProfile?.customJdbcJars ?? []).join('\n'),
  )
  const [uriPasteOpen, setUriPasteOpen] = useState(false)
  const [uriPasteText, setUriPasteText] = useState('')
  const [uriPasteError, setUriPasteError] = useState<string | null>(null)
  const [dbSecret, setDbSecret] = useState('')
  const [dbConnecting, setDbConnecting] = useState(false)
  const [dbError, setDbError] = useState<string | null>(null)
  const [dbTested, setDbTested] = useState(false)
  const [dbTestResult, setDbTestResult] = useState<{ version: string; latencyMs: number } | null>(null)
  const [dbTesting, setDbTesting] = useState(false)
  const [dbTestError, setDbTestError] = useState<string | null>(null)
  const [showImport, setShowImport] = useState(false)

  // ---- DB Transport (SSH Tunnel / SOCKS5 / HTTP Proxy) state ----
  const initTransport = editDbProfile?.transport
  const [dbTransportEnabled, setDbTransportEnabled] = useState<boolean>(
    !!initTransport && initTransport.mode !== 'direct',
  )
  const [dbTransportMode, setDbTransportMode] = useState<Exclude<DbTransportMode, 'direct'>>(
    initTransport && initTransport.mode !== 'direct' ? initTransport.mode : 'sshTunnel',
  )
  const [dbSshSource, setDbSshSource] = useState<SshTunnelSource>(() => {
    if (initTransport?.mode === 'sshTunnel') {
      return initTransport.source === 'inline' ? 'inline' : 'reuse'
    }
    return vaultSshProfiles.length > 0 ? 'reuse' : 'inline'
  })
  const [dbSshHostId, setDbSshHostId] = useState<string>(() => {
    if (initTransport?.sshHostId) return initTransport.sshHostId
    return vaultSshProfiles[0]?.id ?? ''
  })
  const [dbSshHost, setDbSshHost] = useState(initTransport?.host ?? '')
  const [dbSshPort, setDbSshPort] = useState(String(initTransport?.port ?? 22))
  const [dbSshUser, setDbSshUser] = useState(initTransport?.user ?? '')
  const [dbSshAuthMethod, setDbSshAuthMethod] = useState<AuthMethod['method']>(
    !webMode && initTransport?.auth?.method === 'keyFile' ? 'keyFile' : 'password',
  )
  const [dbSshKeyPath, setDbSshKeyPath] = useState(
    initTransport?.auth?.method === 'keyFile' ? initTransport.auth.path : '',
  )
  const [dbSshProxyCommand, setDbSshProxyCommand] = useState(initTransport?.proxyCommand ?? '')
  const [dbSshJumpOn, setDbSshJumpOn] = useState(!!initTransport?.jump?.host)
  const [dbSshJumpHost, setDbSshJumpHost] = useState(initTransport?.jump?.host ?? '')
  const [dbSshJumpPort, setDbSshJumpPort] = useState(String(initTransport?.jump?.port ?? 22))
  const [dbSshJumpUser, setDbSshJumpUser] = useState(initTransport?.jump?.user ?? '')
  // Transient in-memory transport secrets (NEVER persisted to DbProfile)
  const [dbSshSecret, setDbSshSecret] = useState('')
  const [dbSshJumpSecret, setDbSshJumpSecret] = useState('')
  const [dbTrustHostKey, setDbTrustHostKey] = useState<string | undefined>(undefined)

  const [dbProxyHost, setDbProxyHost] = useState(initTransport?.proxyHost ?? '')
  const [dbProxyPort, setDbProxyPort] = useState(() => {
    if (initTransport?.proxyPort) return String(initTransport.proxyPort)
    return initTransport?.mode === 'httpProxy' ? '8080' : '1080'
  })
  const [dbProxyUser, setDbProxyUser] = useState(initTransport?.proxyUsername ?? '')
  const [dbProxyPassword, setDbProxyPassword] = useState('')

  // Transport test state (`db_test_transport`)
  const [transportTesting, setTransportTesting] = useState(false)
  const [transportTestResult, setTransportTestResult] = useState<TransportTestResult | null>(null)
  const [transportTestError, setTransportTestError] = useState<string | null>(null)
  const [pendingHostKey, setPendingHostKey] = useState<{ hostPort: string; fingerprint: string } | null>(null)

  const handleTransportModeChange = (next: string) => {
    const mode = next as Exclude<DbTransportMode, 'direct'>
    setDbTransportMode(mode)
    if (mode === 'socks5' && (!dbProxyPort || dbProxyPort === '8080')) setDbProxyPort('1080')
    if (mode === 'httpProxy' && (!dbProxyPort || dbProxyPort === '1080')) setDbProxyPort('8080')
    setTransportTestResult(null)
    setTransportTestError(null)
    setPendingHostKey(null)
  }

  /** Build the non-secret DbTunnelProfile from current form state (safe to persist). */
  function currentTunnelProfile(): DbTunnelProfile | undefined {
    if (isFileDb || !dbTransportEnabled) return undefined
    if (dbTransportMode === 'sshTunnel') {
      const auth: AuthMethod =
        !webMode && dbSshAuthMethod === 'keyFile'
          ? { method: 'keyFile', path: dbSshKeyPath.trim() }
          : { method: 'password' }
      const jump =
        dbSshSource === 'inline' && dbSshJumpOn && dbSshJumpHost.trim()
          ? {
              host: dbSshJumpHost.trim(),
              port: Number(dbSshJumpPort) || 22,
              user: dbSshJumpUser.trim(),
              auth: { method: 'password' as const },
            }
          : undefined
      return sanitizeTunnelProfile({
        mode: 'sshTunnel',
        source: dbSshSource,
        ...(dbSshSource === 'reuse' && dbSshHostId ? { sshHostId: dbSshHostId } : {}),
        ...(dbSshSource === 'inline'
          ? {
              host: dbSshHost.trim(),
              port: Number(dbSshPort) || 22,
              user: dbSshUser.trim(),
              auth,
              ...(jump ? { jump } : {}),
              ...(!webMode && dbSshProxyCommand.trim() ? { proxyCommand: dbSshProxyCommand.trim() } : {}),
            }
          : {}),
      })
    }
    const defaultProxyPort = dbTransportMode === 'socks5' ? 1080 : 8080
    return sanitizeTunnelProfile({
      mode: dbTransportMode,
      proxyHost: dbProxyHost.trim(),
      proxyPort: Number(dbProxyPort) || defaultProxyPort,
      ...(dbProxyUser.trim() ? { proxyUsername: dbProxyUser.trim() } : {}),
    })
  }

  /** Build runtime DbTransportConfig (with Vault host details + transient in-memory secrets). */
  function currentRuntimeTransport(overrideTrustHostKey?: string): DbTransportConfig | undefined {
    const tunnelProfile = currentTunnelProfile()
    return buildRuntimeTransportConfig(
      tunnelProfile,
      {
        sshSecret: dbSshSecret || undefined,
        jumpSecret: dbSshJumpSecret || undefined,
        proxyPassword: dbProxyPassword || undefined,
        trustHostKey: overrideTrustHostKey ?? dbTrustHostKey,
      },
      vaultSshProfiles,
      { isServerMode: webMode },
    )
  }

  const routePreview = buildTransportRoutePreview(
    currentTunnelProfile(),
    dbHost,
    dbPort || currentEngine?.defaultPort,
    vaultSshProfiles.map(h => ({ id: h.id, name: h.name, host: h.host, port: h.port })),
  )

  const handleEngineChange = (id: string) => {
    setEngine(id)
    setEngineOpen(false)
    setEngineSearch('')
    const eng = findEngine(id)
    if (eng) setDbPort(eng.defaultPort > 0 ? String(eng.defaultPort) : '')
    setDbTested(false)
    setDbTestResult(null)
    setDbTestError(null)
  }

  useEffect(() => {
    if (!isJdbc || !jdbcProfile) { setDriverStatus(null); setDriverErr(null); return }
    let cancelled = false
    setDriverErr(null)
    jdbcDriverStatus(jdbcProfile).then(s => { if (!cancelled) setDriverStatus(s) }).catch(() => {})
    return () => { cancelled = true }
  }, [isJdbc, jdbcProfile])

  const handleDownloadDriver = async () => {
    if (!jdbcProfile) return
    setDriverBusy(true); setDriverErr(null)
    try {
      setDriverStatus(await downloadJdbcDriver(jdbcProfile))
    } catch (e) {
      setDriverErr(dbErrMsg(e))
    } finally {
      setDriverBusy(false)
    }
  }

  const handleImportDriver = async () => {
    if (!jdbcProfile) return
    setDriverBusy(true); setDriverErr(null)
    try {
      setDriverStatus(await importJdbcDriver(jdbcProfile))
    } catch (e) {
      setDriverErr(dbErrMsg(e))
    } finally {
      setDriverBusy(false)
    }
  }

  const handleOpenDriversDir = async () => {
    try { await openJdbcDriversDir() } catch (e) { setDriverErr(dbErrMsg(e)) }
  }

  useEffect(() => {
    setDbTested(false)
    setDbTestResult(null)
    setDbTestError(null)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    dbHost, dbPort, dbUser, dbDatabase, dbOptions, dbSecret,
    dbSsl, dbSslMode, dbCaCertPath, dbClientCertPath, dbClientKeyPath, dbSslNoVerify,
    dbCustomJdbcUrl, dbCustomJdbcClass, dbCustomJdbcJars,
    dbTransportEnabled, dbTransportMode, dbSshSource, dbSshHostId,
    dbSshHost, dbSshPort, dbSshUser, dbSshSecret, dbProxyHost, dbProxyPort, dbProxyUser, dbProxyPassword,
  ])

  useEffect(() => {
    setTransportTestResult(null)
    setTransportTestError(null)
    setPendingHostKey(null)
  }, [
    dbTransportEnabled, dbTransportMode, dbSshSource, dbSshHostId,
    dbSshHost, dbSshPort, dbSshUser, dbSshAuthMethod, dbSshKeyPath, dbSshProxyCommand, dbSshSecret,
    dbSshJumpOn, dbSshJumpHost, dbSshJumpPort, dbSshJumpUser, dbSshJumpSecret,
    dbProxyHost, dbProxyPort, dbProxyUser, dbProxyPassword, dbHost, dbPort,
  ])

  function currentAuth(): AuthMethod {
    return authMethod === 'keyFile'
      ? { method: 'keyFile', path: keyPath.trim() }
      : { method: 'password' }
  }

  function currentJumpAuth(): AuthMethod {
    return jumpAuthMethod === 'keyFile'
      ? { method: 'keyFile', path: jumpKeyPath.trim() }
      : { method: 'password' }
  }

  function currentJumpProfile(): JumpProfile | undefined {
    if (!hostJumpOn) return undefined
    const jHost = (jumpHostRef.current?.value || '').trim()
    const jUser = (jumpUserRef.current?.value || '').trim()
    const jPort = Number(jumpPortRef.current?.value) || 22
    if (!jHost) return undefined
    return { host: jHost, port: jPort, user: jUser, auth: currentJumpAuth() }
  }

  function currentArgs(): SshConnectArgs {
    const host = (hostRef.current?.value || '').trim()
    const user = (userRef.current?.value || '').trim()
    const port = Number(portRef.current?.value) || 22
    const sec = secret.length > 0 ? secret : undefined
    const second = authMethod === 'keyFile' && secondFactor.length > 0 ? secondFactor : undefined
    let jump: SshConnectArgs['jump'] | undefined
    if (hostJumpOn) {
      const jHost = (jumpHostRef.current?.value || '').trim()
      const jUser = (jumpUserRef.current?.value || '').trim()
      const jPort = Number(jumpPortRef.current?.value) || 22
      if (jHost) {
        const jSec = jumpSecret.length > 0 ? jumpSecret : undefined
        jump = { host: jHost, port: jPort, user: jUser, auth: currentJumpAuth(), secret: jSec }
      }
    }
    return { host, port, user, auth: currentAuth(), secret: sec, ...(second ? { secondFactor: second } : {}), jump }
  }

  async function runTest() {
    const args = currentArgs()
    if (!args.host || !args.user || testing) return
    setTesting(true)
    setTestResult(null)
    try {
      const result = await sshTest(args)
      setTestResult(result)
    } catch (err) {
      setTestResult({ ok: false, latencyMs: 0, error: dbErrMsg(err) })
    } finally {
      setTesting(false)
    }
  }

  function handleSave() {
    if (isEdit && editHost) {
      const host = (hostRef.current?.value || '').trim()
      const user = (userRef.current?.value || '').trim()
      const port = Number(portRef.current?.value) || 22
      const name = (nameRef.current?.value || '').trim() || host
      const notes = (notesRef.current?.value || '').trim()
      const auth = currentAuth()
      const jump = currentJumpProfile()
      try {
        saveProfile({
          id: editHost.id,
          name,
          host,
          port,
          user,
          auth,
          jump,
          ...(group ? { group } : {}),
          ...(notes ? { notes } : {}),
          ...(editHost.os ? { os: editHost.os } : {}),
        })
      } catch { /* localStorage unavailable */ }
      onSaved?.()
      onClose()
      return
    }
    if (kind === 'host' && proto === 'rdp' && onSaveRdp) {
      const host = (hostRef.current?.value || '').trim()
      if (!host) { hostRef.current?.focus(); return }
      const name = (nameRef.current?.value || '').trim() || host
      const user = (userRef.current?.value || '').trim()
      const port = Number(portRef.current?.value) || 3389
      onSaveRdp({ name, host, port, user, group })
      onClose()
      return
    }
    if (kind === 'host' && proto === 'vnc' && onSaveVnc) {
      const host = (hostRef.current?.value || '').trim()
      if (!host) { hostRef.current?.focus(); return }
      const name = (nameRef.current?.value || '').trim() || host
      const port = Number(portRef.current?.value) || 5900
      onSaveVnc({ name, host, port, password: secret, group })
      onClose()
      return
    }
    if (kind === 'host' && (proto === 'local' || proto === 'serial' || proto === 'telnet' || proto === 'mosh') && onOpenTerminal) {
      const name = (nameRef.current?.value || '').trim()
      const persist = (p: Omit<ConnectionProfile, 'auth'>) => {
        try {
          saveProfile({ ...p, auth: { method: 'password' }, ...(group ? { group } : {}) } as ConnectionProfile)
        } catch { /* ignore */ }
        onSaved?.()
      }
      if (proto === 'telnet') {
        const host = (hostRef.current?.value || '').trim()
        if (!host) { hostRef.current?.focus(); return }
        const port = Number(portRef.current?.value) || 23
        persist({ id: `telnet-${host}:${port}`, name: name || host, host, port, user: '', proto: 'telnet' })
        onOpenTerminal({ proto: 'telnet', name: name || host, host, port })
      } else if (proto === 'mosh') {
        const host = (hostRef.current?.value || '').trim()
        const user = (userRef.current?.value || '').trim()
        if (!host) { hostRef.current?.focus(); return }
        persist({ id: `mosh-${user}@${host}`, name: name || host, host, port: 0, user, proto: 'mosh' })
        onOpenTerminal({ proto: 'mosh', name: name || host, host, user })
      } else if (proto === 'serial') {
        const sp = (serialPortRef.current?.value || '').trim()
        if (!sp) { serialPortRef.current?.focus(); return }
        const b = Number(baud) || 115200
        persist({ id: `serial-${sp}`, name: name || sp, host: '', port: 0, user: '', proto: 'serial', serialPort: sp, baud: b })
        onOpenTerminal({ proto: 'serial', name: name || sp, serialPort: sp, baud: b })
      } else {
        const label = name || 'Local'
        persist({ id: `local-${label}`, name: label, host: '', port: 0, user: '', proto: 'local' })
        onOpenTerminal({ proto: 'local', name: label })
      }
      onClose()
      return
    }
    if (kind === 'host' && proto === 'ssh' && onConnect) {
      const host = (hostRef.current?.value || '').trim()
      const user = (userRef.current?.value || '').trim()
      const port = Number(portRef.current?.value) || 22
      const name = (nameRef.current?.value || '').trim() || host
      const notes = (notesRef.current?.value || '').trim()
      const auth = currentAuth()
      const args = currentArgs()
      const jump = currentJumpProfile()
      const profileId = `live-${host}:${port}-${user}`
      try {
        saveProfile({ id: profileId, name, host, port, user, auth, jump, ...(group ? { group } : {}), ...(notes ? { notes } : {}) })
      } catch { /* ignore */ }
      onConnect(args, { name, profileId })
    }
    onClose()
  }

  useEffect(() => {
    if (!engineOpen) return
    function handleClickOutside(e: MouseEvent) {
      if (engineRef.current && !engineRef.current.contains(e.target as Node)) {
        setEngineOpen(false)
        setEngineSearch('')
      }
    }
    window.addEventListener('mousedown', handleClickOutside)
    return () => window.removeEventListener('mousedown', handleClickOutside)
  }, [engineOpen])

  const isCustomJdbc = engine === 'custom_jdbc'
  const isSqlServer = currentEngine?.dbType === 'sqlserver'

  const handleSslModeChange = (nextMode: string) => {
    setDbSslMode(nextMode)
    if (nextMode === 'verify-full' || nextMode === 'verify-ca' || nextMode === 'disable') {
      setDbSslNoVerify(false)
    }
  }

  const handleSslNoVerifyChange = (checked: boolean) => {
    setDbSslNoVerify(checked)
    if (checked && (dbSslMode === 'verify-full' || dbSslMode === 'verify-ca')) {
      setDbSslMode('require')
    }
  }

  const applyConnectionUri = (raw: string) => {
    const parsed = parseConnectionUri(raw)
    if (!parsed.ok) {
      setUriPasteError(parsed.error)
      return
    }
    const v = parsed.value
    setEngine(v.engineId)
    setDbHost(v.host)
    setDbPort(String(v.port))
    if (v.user) setDbUser(v.user)
    if (v.secret !== undefined) setDbSecret(v.secret)
    if (v.database !== undefined) setDbDatabase(v.database)
    if (v.options !== undefined) setDbOptions(v.options)
    if (v.ssl !== undefined) setDbSsl(v.ssl)
    if (v.sslMode !== undefined) handleSslModeChange(v.sslMode)
    if (v.sslRejectUnauthorized === false) handleSslNoVerifyChange(true)
    if (v.sslRejectUnauthorized === true) setDbSslNoVerify(false)
    if (v.customJdbcUrl !== undefined) setDbCustomJdbcUrl(v.customJdbcUrl)
    if (v.customJdbcClass !== undefined) setDbCustomJdbcClass(v.customJdbcClass)
    setUriPasteError(null)
    setUriPasteText('')
    setUriPasteOpen(false)
  }

  function parsePositiveInt(raw: string): number | undefined {
    const n = Number(raw.trim())
    return Number.isFinite(n) && n > 0 ? Math.floor(n) : undefined
  }

  function splitList(raw: string): string[] {
    return raw
      .split(/[\n,]+/)
      .map(s => s.trim())
      .filter(Boolean)
  }

  function buildDbProfileForSave(): DbProfile {
    const id = editDbProfile ? editDbProfile.id : generateProfileId()
    const eng = findEngine(engine)
    const cleanTransport = currentTunnelProfile()
    const effectiveSsl = !isFileDb && dbSsl && dbSslMode !== 'disable'
    const prodDbs = splitList(dbProdDatabases)
    const visiblePatterns = splitList(dbVisiblePatterns)
    const customJars = splitList(dbCustomJdbcJars)
    const connectTimeoutSecs = parsePositiveInt(dbConnectTimeout)
    const queryTimeoutSecs = parsePositiveInt(dbQueryTimeout)
    const writeTimeoutSecs = parsePositiveInt(dbWriteTimeout)
    const manualTransactionTimeoutSecs = parsePositiveInt(dbManualTxTimeout)
    const idleDisconnectSecs = parsePositiveInt(dbIdleDisconnect)
    const keepaliveIntervalSecs = parsePositiveInt(dbKeepaliveInterval)

    return {
      id,
      ...(group ? { group } : {}),
      name: dbName,
      dbType: eng?.dbType ?? 'postgres',
      engineId: engine,
      ...(eng?.driverProfile ? { driverProfile: eng.driverProfile } : {}),
      host: dbHost,
      port: isFileDb ? 0 : Number(dbPort) || 0,
      user: isFileDb ? '' : dbUser,
      ...(!isFileDb && dbDatabase ? { database: dbDatabase } : {}),
      ...(dbNotes.trim() ? { notes: dbNotes.trim() } : {}),
      ...(!isFileDb && dbOptions.trim() ? { options: dbOptions.trim() } : {}),
      ...(effectiveSsl ? { ssl: true } : {}),
      ...(!isFileDb && dbSsl && dbSslMode ? { sslMode: dbSslMode } : {}),
      ...(effectiveSsl && !webMode && dbCaCertPath.trim() ? { caCertPath: dbCaCertPath.trim() } : {}),
      ...(effectiveSsl && !webMode && !isSqlServer && dbClientCertPath.trim()
        ? { clientCertPath: dbClientCertPath.trim() }
        : {}),
      ...(effectiveSsl && !webMode && !isSqlServer && dbClientKeyPath.trim()
        ? { clientKeyPath: dbClientKeyPath.trim() }
        : {}),
      ...(effectiveSsl && dbSslNoVerify && dbSslMode !== 'verify-full' && dbSslMode !== 'verify-ca'
        ? { sslRejectUnauthorized: false }
        : {}),
      ...(!isFileDb && cleanTransport ? { transport: cleanTransport } : {}),
      ...(dbIsProduction ? { isProduction: true } : {}),
      ...(dbReadOnly ? { readOnly: true } : {}),
      ...(dbIsProduction || dbWatermark ? { watermark: dbWatermark } : {}),
      ...(!dbSavePassword ? { savePassword: false } : {}),
      ...(prodDbs.length ? { productionDatabases: prodDbs } : {}),
      ...(visiblePatterns.length ? { visibleDatabasePatterns: visiblePatterns } : {}),
      ...(connectTimeoutSecs ? { connectTimeoutSecs } : {}),
      ...(queryTimeoutSecs ? { queryTimeoutSecs } : {}),
      ...(writeTimeoutSecs ? { writeTimeoutSecs } : {}),
      ...(manualTransactionTimeoutSecs ? { manualTransactionTimeoutSecs } : {}),
      ...(idleDisconnectSecs ? { idleDisconnectSecs } : {}),
      ...(keepaliveIntervalSecs ? { keepaliveIntervalSecs } : {}),
      ...(dbInitScript.trim() ? { initScript: dbInitScript.trim() } : {}),
      ...(isCustomJdbc && !webMode && dbCustomJdbcUrl.trim() ? { customJdbcUrl: dbCustomJdbcUrl.trim() } : {}),
      ...(isCustomJdbc && !webMode && dbCustomJdbcClass.trim() ? { customJdbcClass: dbCustomJdbcClass.trim() } : {}),
      ...(isCustomJdbc && !webMode && customJars.length ? { customJdbcJars: customJars } : {}),
    }
  }

  const handleTestTransport = async (overrideTrustHostKey?: string) => {
    const runtimeTransport = currentRuntimeTransport(overrideTrustHostKey)
    if (!runtimeTransport || transportTesting) return
    const targetPort = Number(dbPort) || currentEngine?.defaultPort || 0
    setTransportTesting(true)
    setTransportTestResult(null)
    setTransportTestError(null)
    setPendingHostKey(null)
    try {
      const res = await testTransport(runtimeTransport, dbHost.trim(), targetPort)
      setTransportTestResult(res)
    } catch (err) {
      const structured = parseDbError(err)
      if (structured?.kind === 'HostKeyUnknown' && structured.details) {
        const hostPort = String(structured.details.hostPort ?? '')
        const fingerprint = String(structured.details.fingerprint ?? '')
        if (hostPort && fingerprint) {
          setPendingHostKey({ hostPort, fingerprint })
        }
      }
      setTransportTestError(dbErrMsg(err))
    } finally {
      setTransportTesting(false)
    }
  }

  const handleTestConnection = async () => {
    if (isFileDb && !dbHost.trim()) return
    if (isCustomJdbc && (webMode || !dbCustomJdbcUrl.trim())) return
    setDbTested(false)
    setDbTestResult(null)
    setDbTestError(null)
    setDbTesting(true)
    try {
      const profile = buildDbProfileForSave()
      const runtimeTransport = currentRuntimeTransport()
      const connectArgs = dbConnectArgsFromProfile(
        profile,
        isFileDb ? undefined : dbSecret || undefined,
        runtimeTransport,
      )
      const result = await testConnection(connectArgs)
      setDbTestResult(result)
      setDbTested(true)
    } catch (err) {
      const structured = parseDbError(err)
      if (structured?.kind === 'HostKeyUnknown' && structured.details) {
        const hostPort = String(structured.details.hostPort ?? '')
        const fingerprint = String(structured.details.fingerprint ?? '')
        if (hostPort && fingerprint) {
          setPendingHostKey({ hostPort, fingerprint })
        }
      }
      setDbTestError(dbErrMsg(err))
    } finally {
      setDbTesting(false)
    }
  }

  const handleDbSave = async (reconnectAfterSave = false) => {
    if (isFileDb && !dbHost.trim()) return
    if (isCustomJdbc && (webMode || !dbCustomJdbcUrl.trim())) return
    const profile = buildDbProfileForSave()
    const runtimeTransport = currentRuntimeTransport()

    // EDIT mode: update saved profile in place WITHOUT auto-connecting unless user explicitly chose Save & Reconnect.
    if (isEdit) {
      saveDbConnection(profile)
      onSaved?.()
      if (reconnectAfterSave && onReconnectDb) {
        const usedSecret = isFileDb ? '' : dbSecret
        setDbSecret('')
        onClose()
        onReconnectDb(profile, usedSecret || undefined, runtimeTransport)
        return
      }
      setDbSecret('')
      onClose()
      return
    }

    // CREATE mode: save profile (zero secrets) and immediately connect.
    setDbError(null)
    setDbConnecting(true)
    saveDbConnection(profile)
    try {
      const connectArgs = dbConnectArgsFromProfile(
        profile,
        isFileDb ? undefined : dbSecret || undefined,
        runtimeTransport,
      )
      const result = await dbConnect(connectArgs, profile.name)
      setActiveDbConnection(result, profile)
      const usedSecret = isFileDb ? '' : dbSecret
      setDbSecret('')
      setDbConnecting(false)
      onConnected?.(profile, usedSecret)
      onClose()
      return
    } catch (err) {
      const msg = dbErrMsg(err)
      const structured = parseDbError(err)
      if (structured?.kind === 'HostKeyUnknown' && structured.details) {
        const hostPort = String(structured.details.hostPort ?? '')
        const fingerprint = String(structured.details.fingerprint ?? '')
        if (hostPort && fingerprint) {
          setPendingHostKey({ hostPort, fingerprint })
        }
      }
      if (!msg.includes('Tauri runtime')) {
        setDbError(/auth|password/i.test(msg) ? t('modals.connectErrorAuth') : msg)
        setDbConnecting(false)
        return
      }
      setDbSecret('')
      setDbConnecting(false)
      onClose()
    }
  }

  const engineSearchQuery = engineSearch.trim().toLocaleLowerCase()
  const visibleEngineGroups = enginesByGroup()
    .map(({ group: g, engines }) => ({
      group: g,
      engines: engineSearchQuery
        ? engines.filter(item =>
            `${item.label} ${item.id} ${String(t(`modals.engineGroup.${g}` as const))}`
              .toLocaleLowerCase()
              .includes(engineSearchQuery),
          )
        : engines,
    }))
    .filter(({ engines }) => engines.length > 0)

  const dbSubTabs: Array<{ id: DbModalTab; label: string; dot?: boolean }> = [
    { id: 'basic', label: t('modals.tabBasic') },
    ...(!isFileDb
      ? [
          { id: 'transport' as const, label: t('modals.tabTransport'), dot: dbTransportEnabled },
          { id: 'ssl' as const, label: t('modals.tabSsl'), dot: dbSsl && dbSslMode !== 'disable' },
        ]
      : []),
    { id: 'safety', label: t('modals.tabSafety'), dot: dbIsProduction || dbReadOnly || dbWatermark || !dbSavePassword },
  ]

  return (
    <div
      data-modal-backdrop="true"
      style={{
        position: 'absolute',
        inset: 0,
        zIndex: 60,
        background: 'var(--backdrop-bg)',
        backdropFilter: 'blur(3px)',
        display: hidden ? 'none' : 'grid',
        placeItems: 'center',
      }}
    >
      <div
        data-testid="conn-modal"
        className="pop-in"
        style={{
          width: 620,
          maxWidth: '95vw',
          maxHeight: '86%',
          background: 'var(--surface-card)',
          borderRadius: 18,
          border: '1px solid var(--border-hairline)',
          boxShadow: 'var(--shadow-window)',
          overflow: 'hidden',
          display: 'flex',
          flexDirection: 'column',
        }}
      >
        {/* header */}
        <div
          className="row"
          style={{
            justifyContent: 'space-between',
            padding: '18px 20px 14px',
            borderBottom: '1px solid var(--border-hairline)',
          }}
        >
          <div className="col" style={{ gap: 2 }}>
            <div className="row gap8" style={{ alignItems: 'center' }}>
              <span style={{ fontSize: 17, fontWeight: 700, letterSpacing: '-0.3px', color: 'var(--text-primary)' }}>
                {isEdit ? t('modals.editTitle') : t('modals.newConnection')}
              </span>
              {isEdit && kind === 'db' && dbIsProduction && (
                <span className="tag-prod" data-testid="conn-modal-prod-badge">PROD</span>
              )}
            </div>
            <span style={{ fontSize: 12, color: 'var(--text-faint)' }}>
              {isEdit ? t('modals.editSub') : t('modals.newConnectionSub')}
            </span>
          </div>
          <div className="row gap8" style={{ alignItems: 'center' }}>
            {!isEdit && kind === 'db' && (
              <button type="button" className="btn btn-ghost sm" onClick={() => setShowImport(true)} title={t('importConn.title')}>
                <Icon name="download" size={14} /> {t('modals.importConnections')}
              </button>
            )}
            <IconBtn name="x" size={16} variant="bare" onClick={onClose} />
          </div>
        </div>

        {/* kind toggle cards — NEW mode only; hidden in EDIT mode; 0px height delta */}
        {!isEdit && (
          <div data-testid="kind-cards" className="row gap10" style={{ padding: '14px 20px 10px' }}>
            {[
              { id: 'host', icon: 'server', label: t('modals.kindHost'), sub: t('modals.kindHostSub') },
              { id: 'db', icon: 'database', label: t('modals.kindDb'), sub: t('modals.kindDbSub') },
            ].map(o => {
              const active = kind === o.id
              return (
                <button
                  key={o.id}
                  type="button"
                  data-testid={`kind-card-${o.id}`}
                  className={`conn-kind-card ${active ? 'active' : ''}`}
                  onClick={() => setKind(o.id)}
                >
                  <div className="row gap10">
                    <div
                      className="icon-badge"
                      style={{
                        width: 36,
                        height: 36,
                        borderRadius: 10,
                        background: active ? 'var(--accent-soft)' : 'var(--surface-sunken)',
                        color: active ? 'var(--accent-primary)' : 'var(--text-tertiary)',
                      }}
                    >
                      <Icon name={o.icon} size={18} />
                    </div>
                    <div className="col" style={{ lineHeight: 1.3 }}>
                      <span style={{ fontSize: 13.5, fontWeight: 700, color: active ? 'var(--accent-primary)' : 'var(--text-primary)' }}>
                        {o.label}
                      </span>
                      <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{o.sub}</span>
                    </div>
                  </div>
                </button>
              )
            })}
          </div>
        )}

        {/* 4 transparent DB sub-tabs (hidden in Host mode; file DB omits SSH/Proxy & SSL/TLS) */}
        {kind === 'db' && (
          <div data-testid="db-subtabs" className="conn-modal-tabs" role="tablist" aria-label={t('modals.kindDb')}>
            {dbSubTabs.map(tab => (
              <button
                key={tab.id}
                type="button"
                role="tab"
                data-testid={`db-tab-${tab.id}`}
                aria-selected={dbTab === tab.id}
                className={dbTab === tab.id ? 'on' : ''}
                onClick={() => setDbTab(tab.id)}
              >
                <span>{tab.label}</span>
                {tab.dot && <span className="tab-dot-ind" />}
              </button>
            ))}
          </div>
        )}

        {/* body */}
        <div className="grow scrollon" style={{ overflowY: 'auto', padding: '14px 20px 12px' }}>
          {/* Active connection notice in DB edit mode */}
          {kind === 'db' && isEdit && isEditedDbActive && (
            <div
              role="status"
              className="row gap8"
              style={{
                marginBottom: 12,
                padding: '8px 10px',
                borderRadius: 10,
                border: '1px solid var(--border-hairline)',
                background: 'var(--surface-subtle)',
                fontSize: 11.5,
                color: 'var(--text-secondary)',
              }}
            >
              <Icon name="info" size={14} style={{ color: 'var(--accent-primary)', flex: 'none' }} />
              <span>{t('modals.editActiveReconnectHint')}</span>
            </div>
          )}

          {/* ==================== DB MODE ==================== */}
          {kind === 'db' && dbTab === 'basic' && (
            <div className="col gap12">
              {/* engine picker */}
              <div className="col" style={{ gap: 6 }}>
                <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                  <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.engine')}</span>
                  <button
                    type="button"
                    data-testid="btn-paste-uri"
                    className="btn btn-ghost sm"
                    style={{ height: 22, padding: '0 6px', fontSize: 11, color: 'var(--accent-primary)' }}
                    onClick={() => {
                      setUriPasteOpen(o => !o)
                      setUriPasteError(null)
                    }}
                  >
                    {t('modals.pasteUri')}
                  </button>
                </div>
                {uriPasteOpen && (
                  <div
                    data-testid="uri-paste-panel"
                    className="col gap6"
                    style={{
                      padding: '8px 10px',
                      borderRadius: 10,
                      border: '1px solid var(--border-hairline)',
                      background: 'var(--surface-subtle)',
                    }}
                  >
                    <div className="row gap6">
                      <input
                        data-testid="uri-paste-input"
                        value={uriPasteText}
                        onChange={e => {
                          setUriPasteText(e.target.value)
                          setUriPasteError(null)
                        }}
                        onKeyDown={e => {
                          if (e.key === 'Enter') {
                            e.preventDefault()
                            applyConnectionUri(uriPasteText)
                          }
                        }}
                        placeholder={t('modals.pasteUriPlaceholder')}
                        className="mono grow"
                        style={{
                          height: 32,
                          padding: '0 10px',
                          borderRadius: 8,
                          border: '1px solid var(--border-hairline-alt)',
                          backgroundColor: 'var(--surface-card)',
                          fontSize: 12,
                          color: 'var(--text-primary)',
                          outline: 'none',
                        }}
                      />
                      <button
                        type="button"
                        data-testid="uri-paste-apply"
                        className="btn btn-secondary sm"
                        onClick={() => applyConnectionUri(uriPasteText)}
                      >
                        {t('modals.pasteUriApply')}
                      </button>
                    </div>
                    {uriPasteError && (
                      <span style={{ fontSize: 11, color: 'var(--danger-fg)' }}>{uriPasteError}</span>
                    )}
                  </div>
                )}
                <div ref={engineRef} style={{ position: 'relative' }}>
                  <button
                    type="button"
                    aria-haspopup="dialog"
                    aria-expanded={engineOpen}
                    onClick={() => {
                      if (engineOpen) setEngineSearch('')
                      setEngineOpen(!engineOpen)
                    }}
                    style={{
                      width: '100%',
                      display: 'flex',
                      alignItems: 'center',
                      gap: 8,
                      height: 36,
                      padding: '0 12px',
                      borderRadius: 10,
                      border: '1px solid var(--border-hairline-alt)',
                      backgroundColor: 'var(--surface-sunken)',
                      cursor: 'pointer',
                      textAlign: 'left',
                    }}
                  >
                    {(() => {
                      const sel = findEngine(engine) || findEngine('postgres')!
                      const m = D.engineMeta[sel.id] || {}
                      return (
                        <>
                          <EngineGlyph id={sel.id} short={sel.short} color={m.color || 'var(--text-secondary)'} />
                          <span style={{ flex: 1, fontSize: 13, color: 'var(--text-primary)' }}>{sel.label}</span>
                          <Icon
                            name="chevron-down"
                            size={14}
                            style={{
                              color: 'var(--text-faint)',
                              transform: engineOpen ? 'rotate(180deg)' : 'rotate(0deg)',
                              transition: 'transform .14s',
                            }}
                          />
                        </>
                      )
                    })()}
                  </button>
                  {engineOpen && (
                    <div
                      role="dialog"
                      aria-label={t('modals.engine')}
                      style={{
                        position: 'absolute',
                        top: 'calc(100% + 4px)',
                        left: 0,
                        right: 0,
                        zIndex: 80,
                        background: 'var(--surface-card)',
                        border: '1px solid var(--border-hairline)',
                        borderRadius: 10,
                        boxShadow: 'var(--shadow-dropdown)',
                        maxHeight: 300,
                        overflowY: 'auto',
                      }}
                    >
                      <div style={{ position: 'sticky', top: 0, zIndex: 1, padding: 8, background: 'var(--surface-card)', borderBottom: '1px solid var(--border-hairline)' }}>
                        <div style={{ position: 'relative' }}>
                          <Icon name="search" size={14} style={{ position: 'absolute', left: 10, top: '50%', transform: 'translateY(-50%)', color: 'var(--text-faint)', pointerEvents: 'none' }} />
                          <input
                            autoFocus
                            type="search"
                            aria-label={t('modals.engineSearch')}
                            placeholder={t('modals.engineSearch')}
                            value={engineSearch}
                            onChange={e => setEngineSearch(e.target.value)}
                            onKeyDown={e => {
                              if (e.key === 'Escape') {
                                setEngineOpen(false)
                                setEngineSearch('')
                              }
                            }}
                            style={{
                              width: '100%',
                              height: 32,
                              padding: '0 10px 0 30px',
                              borderRadius: 8,
                              border: '1px solid var(--border-hairline-alt)',
                              backgroundColor: 'var(--surface-sunken)',
                              color: 'var(--text-primary)',
                              fontSize: 12.5,
                              outline: 'none',
                            }}
                          />
                        </div>
                      </div>
                      {visibleEngineGroups.map(({ group: g, engines }) => (
                        <div key={g}>
                          <div style={{ padding: '7px 12px 3px', fontSize: 10.5, fontWeight: 700, letterSpacing: '0.04em', textTransform: 'uppercase', color: 'var(--text-faint)' }}>
                            {t(`modals.engineGroup.${g}` as const)}
                          </div>
                          {engines.map(e => {
                            const active = engine === e.id
                            const m = D.engineMeta[e.id] || {}
                            return (
                              <button
                                key={e.id}
                                type="button"
                                onClick={() => handleEngineChange(e.id)}
                                style={{
                                  width: '100%',
                                  display: 'flex',
                                  alignItems: 'center',
                                  gap: 8,
                                  padding: '8px 12px',
                                  border: 'none',
                                  background: active ? 'var(--accent-soft)' : 'transparent',
                                  cursor: 'pointer',
                                  textAlign: 'left',
                                }}
                              >
                                <EngineGlyph id={e.id} short={e.short} color={m.color || 'var(--text-secondary)'} />
                                <span style={{ flex: 1, fontSize: 13, fontWeight: active ? 600 : 400, color: active ? 'var(--accent-primary)' : 'var(--text-primary)' }}>
                                  {e.label}
                                </span>
                                {active && <Icon name="check" size={13} style={{ color: 'var(--accent-primary)' }} />}
                              </button>
                            )
                          })}
                        </div>
                      ))}
                      {visibleEngineGroups.length === 0 && (
                        <div style={{ padding: '22px 12px', textAlign: 'center', fontSize: 12.5, color: 'var(--text-faint)' }}>
                          {t('modals.engineNoResults')}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              </div>

              {/* JDBC driver card */}
              {isJdbc && !isCustomJdbc && (
                <div className="col" style={{ gap: 8, padding: '10px 12px', borderRadius: 10, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)' }}>
                  <div className="row" style={{ alignItems: 'center', gap: 10 }}>
                    <Icon
                      name={driverStatus?.installed ? 'circle-check' : 'hard-drive'}
                      size={16}
                      style={{ color: driverStatus?.installed ? 'var(--signal-green)' : 'var(--text-tertiary)', flex: 'none' }}
                    />
                    <div className="col" style={{ gap: 1, flex: 1, minWidth: 0 }}>
                      <span style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--text-primary)' }}>
                        {driverStatus?.installed
                          ? t('modals.jdbcDriverReady')
                          : driverStatus?.downloadable ?? JDBC_DOWNLOADABLE.has(jdbcProfile ?? '')
                            ? t('modals.jdbcDriverMissing')
                            : t('modals.jdbcDriverManual')}
                      </span>
                      <span className="mono" style={{ fontSize: 10.5, color: 'var(--text-faint)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                        {driverStatus?.installed
                          ? driverStatus.fileName
                          : driverStatus && !driverStatus.downloadable
                            ? t('modals.jdbcDriverManualHint', { cls: driverStatus.driverClass ?? '' })
                            : (driverStatus?.driverClass ?? currentEngine?.label)}
                      </span>
                      {driverErr && <span style={{ fontSize: 11, color: 'var(--danger-fg)' }}>{driverErr}</span>}
                    </div>
                    {!driverStatus?.installed && (driverStatus?.downloadable ?? JDBC_DOWNLOADABLE.has(jdbcProfile ?? '')) && (
                      <button type="button" className="btn btn-secondary sm" onClick={handleDownloadDriver} disabled={driverBusy} style={{ flex: 'none' }}>
                        {driverBusy
                          ? <><Icon name="refresh-cw" size={14} className="spin" /> {t('modals.jdbcDriverDownloading')}</>
                          : <><Icon name="arrow-down" size={14} /> {t('modals.jdbcDriverDownload')}</>}
                      </button>
                    )}
                  </div>
                  {driverStatus?.driversDir && (
                    <div className="row" style={{ alignItems: 'center', gap: 8 }}>
                      <span style={{ fontSize: 11, color: 'var(--text-tertiary)', flex: 'none' }}>{t('modals.jdbcDriverDir')}</span>
                      <span className="mono" style={{ fontSize: 10.5, color: 'var(--text-faint)', flex: 1, minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', userSelect: 'all' }} title={driverStatus.driversDir}>
                        {driverStatus.driversDir}
                      </span>
                      <button type="button" className="btn btn-ghost sm" onClick={handleOpenDriversDir} style={{ flex: 'none' }}>
                        <Icon name="folder-open" size={13} /> {t('modals.jdbcOpenDir')}
                      </button>
                      <button type="button" className="btn btn-ghost sm" onClick={handleImportDriver} disabled={driverBusy} style={{ flex: 'none' }}>
                        {driverBusy
                          ? <><Icon name="refresh-cw" size={13} className="spin" /> {t('modals.jdbcImporting')}</>
                          : <><Icon name="folder-plus" size={13} /> {t('modals.jdbcImportJar')}</>}
                      </button>
                    </div>
                  )}
                  {driverStatus && !driverStatus.installed && (
                    <span className="mono" style={{ fontSize: 10, color: 'var(--text-faint)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                      {driverStatus.jars.length > 0 ? driverStatus.jars.join('  ·  ') : t('modals.jdbcDriverJarsEmpty')}
                    </span>
                  )}
                </div>
              )}

              {/* Name + Group */}
              <div className="row gap10">
                <Field label={t('modals.fieldName')} value={dbName} onChange={setDbName} placeholder="my-database" w={1.4} />
                <label className="col" style={{ gap: 5, flex: 1 }}>
                  <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldGroup')}</span>
                  <select
                    value={group}
                    onChange={e => setGroup(e.target.value)}
                    aria-label={t('modals.fieldGroup')}
                    style={{
                      height: 36,
                      padding: '0 28px 0 10px',
                      borderRadius: 10,
                      border: '1px solid var(--border-hairline-alt)',
                      backgroundColor: 'var(--surface-sunken)',
                      fontSize: 13,
                      color: 'var(--text-primary)',
                      outline: 'none',
                      cursor: 'pointer',
                    }}
                  >
                    <option value="">{t('modals.groupNone')}</option>
                    {groups.map(g => <option key={g.id} value={g.id}>{g.name}</option>)}
                  </select>
                </label>
              </div>

              {/* Custom JDBC configuration (`custom_jdbc`) */}
              {isCustomJdbc && (
                <div
                  data-testid="custom-jdbc-section"
                  className="col gap10"
                  style={{
                    padding: '10px 12px',
                    borderRadius: 10,
                    border: '1px solid var(--border-hairline)',
                    background: 'var(--surface-subtle)',
                  }}
                >
                  {webMode ? (
                    <span style={{ fontSize: 11.5, color: 'var(--danger-fg)' }}>
                      {t('modals.customJdbcWebDisabled')}
                    </span>
                  ) : (
                    <>
                      <Field
                        label={t('modals.customJdbcUrl')}
                        value={dbCustomJdbcUrl}
                        onChange={setDbCustomJdbcUrl}
                        placeholder="jdbc:h2:mem:app;DB_CLOSE_DELAY=-1"
                        mono
                      />
                      <Field
                        label={t('modals.customJdbcClass')}
                        value={dbCustomJdbcClass}
                        onChange={setDbCustomJdbcClass}
                        placeholder="org.h2.Driver"
                        mono
                      />
                      <TextAreaField
                        label={t('modals.customJdbcJars')}
                        value={dbCustomJdbcJars}
                        onChange={setDbCustomJdbcJars}
                        placeholder="/path/to/driver.jar"
                      />
                    </>
                  )}
                </div>
              )}

              {/* Endpoint fields: File DB vs Network DB */}
              {!isCustomJdbc && (
                <div className="row gap10">
                  <Field
                    label={t(isFileDb ? 'modals.fieldDatabasePath' : 'modals.fieldHost')}
                    value={dbHost}
                    onChange={setDbHost}
                    placeholder={isFileDb ? t('modals.databasePathPlaceholder') : '127.0.0.1'}
                    mono
                    w={2}
                  />
                  {!isFileDb && <Field label={t('modals.fieldPort')} value={dbPort} onChange={setDbPort} numeric mono w={0.8} />}
                </div>
              )}

              {isFileDb && (
                <div className="col gap6" style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>
                  <span>{t(webMode ? 'modals.databasePathServerHint' : 'modals.databasePathHint')}</span>
                  <span>{t('modals.databaseMemoryHint')}</span>
                  {isTauri() && (
                    <button
                      type="button"
                      className="btn btn-secondary sm"
                      style={{ alignSelf: 'flex-start' }}
                      onClick={async () => {
                        try {
                          const { open } = await import('@tauri-apps/plugin-dialog')
                          const picked = await open({
                            multiple: false,
                            filters: [{ name: 'Database', extensions: currentEngine?.dbType === 'duckdb' ? ['duckdb', 'db'] : ['db', 'sqlite', 'sqlite3'] }],
                          })
                          const path = Array.isArray(picked) ? picked[0] : picked
                          if (path) setDbHost(path)
                        } catch (error) {
                          setDbError(dbErrMsg(error))
                        }
                      }}
                    >
                      <Icon name="folder-open" size={14} /> {t('modals.chooseDatabaseFile')}
                    </button>
                  )}
                </div>
              )}

              {!isFileDb && (
                <>
                  <div className="row gap10">
                    <Field label={t('modals.fieldUser')} value={dbUser} onChange={setDbUser} placeholder={t('modals.fieldUserPlaceholder')} mono />
                    <label className="col" style={{ gap: 5, flex: 1 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldPasswordKey')}</span>
                      <div className="conn-input-with-icon">
                        <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                        <input
                          value={dbSecret}
                          onChange={e => setDbSecret(e.target.value)}
                          type="password"
                          placeholder={t('modals.fieldPasswordPlaceholder')}
                          className="mono"
                        />
                      </div>
                    </label>
                  </div>

                  {!credentialStorageEnabled && (
                    <div
                      role="note"
                      className="row gap6"
                      style={{
                        alignItems: 'flex-start',
                        padding: '8px 10px',
                        borderRadius: 10,
                        border: '1px solid color-mix(in srgb, var(--signal-amber) 38%, var(--border-hairline))',
                        background: 'color-mix(in srgb, var(--signal-amber) 9%, var(--surface-card))',
                        color: 'var(--text-secondary)',
                        fontSize: 11,
                        lineHeight: 1.5,
                      }}
                    >
                      <Icon name="shield" size={13} style={{ flex: 'none', marginTop: 2 }} />
                      <span className="grow">{t('modals.credentialStorageDisabled')}</span>
                      {onOpenSecuritySettings && (
                        <button
                          type="button"
                          onClick={onOpenSecuritySettings}
                          style={{ flex: 'none', padding: 0, background: 'none', color: 'var(--accent-primary)', fontSize: 11, fontWeight: 700, textDecoration: 'underline', textUnderlineOffset: 2 }}
                        >
                          {t('modals.openSecuritySettings')}
                        </button>
                      )}
                    </div>
                  )}

                  <div className="row gap10">
                    <Field label={t('modals.fieldDatabase')} value={dbDatabase} onChange={setDbDatabase} placeholder="e.g. orders" mono />
                    <Field label={t('modals.fieldOptions')} value={dbOptions} onChange={setDbOptions} placeholder={t('modals.fieldOptionsPlaceholder')} mono />
                  </div>
                </>
              )}

              <TextAreaField label={t('modals.fieldNotes')} value={dbNotes} onChange={setDbNotes} placeholder={t('modals.fieldNotesPlaceholder')} />
            </div>
          )}

          {/* ==================== DB TAB 2: SSH / PROXY ==================== */}
          {kind === 'db' && !isFileDb && dbTab === 'transport' && (
            <div className="col gap12">
              <div style={{ border: '1px solid var(--border-hairline)', borderRadius: 14, overflow: 'hidden' }}>
                <div
                  className="row"
                  style={{
                    justifyContent: 'space-between',
                    padding: '12px 14px',
                    background: dbTransportEnabled ? 'var(--accent-soft-alt)' : 'var(--surface-subtle)',
                  }}
                >
                  <div className="row gap10">
                    <div
                      className="icon-badge"
                      style={{
                        width: 32,
                        height: 32,
                        borderRadius: 9,
                        background: 'var(--surface-card)',
                        color: dbTransportEnabled ? 'var(--accent-primary)' : 'var(--text-tertiary)',
                      }}
                    >
                      <Icon name="link" size={16} />
                    </div>
                    <div className="col" style={{ lineHeight: 1.3 }}>
                      <span style={{ fontSize: 13, fontWeight: 600, color: 'var(--text-primary)' }}>
                        {t('modals.tunnelTransportTitle')}
                      </span>
                      <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t('modals.tunnelSshSub')}</span>
                    </div>
                  </div>
                  <span data-testid="transport-enable-toggle">
                    <Toggle on={dbTransportEnabled} onChange={setDbTransportEnabled} accent ariaLabel={t('modals.tunnelTransportTitle')} />
                  </span>
                </div>

                {dbTransportEnabled && (
                  <div className="col gap10" style={{ padding: 14, borderTop: '1px solid var(--border-hairline)' }}>
                    {/* 3-mode segmented control: SSH Tunnel / SOCKS5 / HTTP Proxy */}
                    <div data-testid="transport-mode-seg">
                      <Segmented
                        value={dbTransportMode}
                        onChange={handleTransportModeChange}
                        options={[
                          { value: 'sshTunnel', label: t('modals.tunnelModeSsh') },
                          { value: 'socks5', label: t('modals.tunnelModeSocks5') },
                          { value: 'httpProxy', label: t('modals.tunnelModeHttp') },
                        ]}
                      />
                    </div>

                    {/* SSH Tunnel sub-config */}
                    {dbTransportMode === 'sshTunnel' && (
                      <div className="col gap10">
                        <Segmented
                          size="sm"
                          value={dbSshSource}
                          onChange={v => setDbSshSource(v as SshTunnelSource)}
                          options={[
                            { value: 'reuse', label: t('modals.tunnelSourceReuse') },
                            { value: 'inline', label: t('modals.tunnelSourceInline') },
                          ]}
                        />

                        {dbSshSource === 'reuse' ? (
                          <div className="col gap8">
                            <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                              {t('modals.tunnelSelectHost')}
                            </span>
                            {vaultSshProfiles.length > 0 ? (
                              <div className="col gap6">
                                {vaultSshProfiles.map(h => {
                                  const active = (dbSshHostId || vaultSshProfiles[0]?.id) === h.id
                                  return (
                                    <button
                                      key={h.id}
                                      type="button"
                                      onClick={() => setDbSshHostId(h.id)}
                                      style={{
                                        display: 'flex',
                                        alignItems: 'center',
                                        gap: 10,
                                        padding: '8px 10px',
                                        borderRadius: 10,
                                        border: active ? '1.5px solid var(--accent-primary)' : '1px solid var(--border-hairline)',
                                        background: active ? 'var(--accent-soft)' : 'var(--surface-card)',
                                        cursor: 'pointer',
                                        textAlign: 'left',
                                      }}
                                    >
                                      <ConnGlyph
                                        conn={{
                                          id: h.id,
                                          group: h.group ?? '',
                                          kind: 'host',
                                          name: h.name,
                                          sub: `${h.user}@${h.host}:${h.port}`,
                                          icon: 'terminal',
                                          status: 'idle',
                                          proto: 'ssh',
                                          os: h.os,
                                        }}
                                        size={28}
                                        radius={8}
                                      />
                                      <div className="col grow" style={{ lineHeight: 1.25, minWidth: 0 }}>
                                        <span className="ell" style={{ fontSize: 12.5, fontWeight: active ? 600 : 500, color: active ? 'var(--accent-primary)' : 'var(--text-primary)' }}>
                                          {h.name}
                                        </span>
                                        <span className="mono ell" style={{ fontSize: 10.5, color: 'var(--text-faint)' }}>
                                          {h.user ? `${h.user}@` : ''}{h.host}:{h.port}
                                        </span>
                                      </div>
                                      {active && <Icon name="check" size={15} style={{ color: 'var(--accent-primary)', flex: 'none' }} />}
                                    </button>
                                  )
                                })}
                                <label className="col" style={{ gap: 5 }}>
                                  <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                                    {t('modals.tunnelSshSecret')}
                                  </span>
                                  <div className="conn-input-with-icon">
                                    <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                                    <input
                                      type="password"
                                      value={dbSshSecret}
                                      onChange={e => setDbSshSecret(e.target.value)}
                                      placeholder={t('modals.tunnelSshSecretPlaceholder')}
                                      className="mono"
                                    />
                                  </div>
                                </label>
                              </div>
                            ) : (
                              <div
                                className="row"
                                style={{
                                  justifyContent: 'space-between',
                                  gap: 8,
                                  padding: '10px 12px',
                                  borderRadius: 10,
                                  border: '1px solid var(--border-hairline)',
                                  background: 'var(--surface-subtle)',
                                  fontSize: 12,
                                  color: 'var(--text-secondary)',
                                }}
                              >
                                <span>{t('modals.tunnelNoVaultHosts')}</span>
                                <button type="button" className="btn btn-secondary sm" onClick={() => setDbSshSource('inline')}>
                                  {t('modals.tunnelSwitchInline')}
                                </button>
                              </div>
                            )}
                          </div>
                        ) : (
                          <div className="col gap10">
                            <div className="row gap10">
                              <Field label={t('modals.tunnelSshHost')} value={dbSshHost} onChange={setDbSshHost} placeholder="bastion.example.com" mono w={2} />
                              <Field label={t('modals.fieldPort')} value={dbSshPort} onChange={setDbSshPort} numeric mono w={0.8} />
                            </div>
                            <div className="row gap10">
                              <Field label={t('modals.tunnelSshUser')} value={dbSshUser} onChange={setDbSshUser} placeholder="ops" mono />
                              <label className="col" style={{ gap: 5, flex: 1 }}>
                                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                                  {dbSshAuthMethod === 'keyFile' && !webMode ? t('modals.fieldPassphrase') : t('modals.fieldPassword')}
                                </span>
                                <div className="conn-input-with-icon">
                                  <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                                  <input
                                    type="password"
                                    value={dbSshSecret}
                                    onChange={e => setDbSshSecret(e.target.value)}
                                    placeholder={t('modals.fieldPasswordPlaceholder')}
                                    className="mono"
                                  />
                                </div>
                              </label>
                            </div>
                            {!webMode ? (
                              <>
                                <div className="row gap10">
                                  <label className="col" style={{ gap: 5, flex: 1 }}>
                                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.authMethod')}</span>
                                    <select
                                      value={dbSshAuthMethod}
                                      onChange={e => setDbSshAuthMethod(e.target.value as AuthMethod['method'])}
                                      style={{
                                        height: 36,
                                        padding: '0 28px 0 10px',
                                        borderRadius: 10,
                                        border: '1px solid var(--border-hairline-alt)',
                                        backgroundColor: 'var(--surface-sunken)',
                                        fontSize: 13,
                                        color: 'var(--text-primary)',
                                        outline: 'none',
                                        cursor: 'pointer',
                                      }}
                                    >
                                      <option value="password">{t('modals.authPassword')}</option>
                                      <option value="keyFile">{t('modals.authKeyFile')}</option>
                                    </select>
                                  </label>
                                  <Field
                                    label={t('modals.tunnelProxyCommand')}
                                    value={dbSshProxyCommand}
                                    onChange={setDbSshProxyCommand}
                                    placeholder={t('modals.tunnelProxyCommandPlaceholder')}
                                    mono
                                  />
                                </div>
                                {dbSshAuthMethod === 'keyFile' && (
                                  <div className="col" style={{ gap: 5 }}>
                                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.keyPath')}</span>
                                    <div className="row gap8">
                                      <input
                                        value={dbSshKeyPath}
                                        onChange={e => setDbSshKeyPath(e.target.value)}
                                        placeholder={t('modals.keyPathPlaceholder')}
                                        className="mono"
                                        style={{
                                          flex: 1,
                                          minWidth: 0,
                                          height: 36,
                                          padding: '0 12px',
                                          borderRadius: 10,
                                          border: '1px solid var(--border-hairline-alt)',
                                          backgroundColor: 'var(--surface-sunken)',
                                          fontSize: 13,
                                          color: 'var(--text-primary)',
                                          outline: 'none',
                                        }}
                                      />
                                      {isTauri() && (
                                        <button type="button" className="btn btn-secondary" onClick={() => { void pickKeyFile(setDbSshKeyPath) }} style={{ height: 36, flex: 'none' }}>
                                          <Icon name="folder-open" size={14} /> {t('modals.chooseKeyFile')}
                                        </button>
                                      )}
                                    </div>
                                  </div>
                                )}
                              </>
                            ) : (
                              <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t('modals.tunnelWebKeyFileDisabled')}</span>
                            )}

                            {/* Optional inline ProxyJump hop */}
                            <div className="row" style={{ justifyContent: 'space-between', padding: '6px 0' }}>
                              <span style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-secondary)' }}>{t('modals.tunnelProxyTitle')}</span>
                              <Toggle size="sm" on={dbSshJumpOn} onChange={setDbSshJumpOn} accent />
                            </div>
                            {dbSshJumpOn && (
                              <div className="col gap8" style={{ padding: 10, borderRadius: 10, background: 'var(--surface-subtle)', border: '1px solid var(--border-hairline)' }}>
                                <div className="row gap10">
                                  <Field label={t('modals.proxyJumpHost')} value={dbSshJumpHost} onChange={setDbSshJumpHost} placeholder="jump.example.com" mono w={2} />
                                  <Field label={t('modals.fieldPort')} value={dbSshJumpPort} onChange={setDbSshJumpPort} numeric mono w={0.8} />
                                </div>
                                <div className="row gap10">
                                  <Field label={t('modals.proxyJumpUser')} value={dbSshJumpUser} onChange={setDbSshJumpUser} placeholder="ec2-user" mono />
                                  <label className="col" style={{ gap: 5, flex: 1 }}>
                                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.proxyJumpSecret')}</span>
                                    <div className="conn-input-with-icon">
                                      <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                                      <input
                                        type="password"
                                        value={dbSshJumpSecret}
                                        onChange={e => setDbSshJumpSecret(e.target.value)}
                                        placeholder={t('modals.proxyJumpSecret')}
                                        className="mono"
                                      />
                                    </div>
                                  </label>
                                </div>
                              </div>
                            )}
                          </div>
                        )}
                      </div>
                    )}

                    {/* SOCKS5 / HTTP Proxy sub-config */}
                    {(dbTransportMode === 'socks5' || dbTransportMode === 'httpProxy') && (
                      <div className="col gap10">
                        <div className="row gap10">
                          <Field label={t('modals.tunnelProxyHost')} value={dbProxyHost} onChange={setDbProxyHost} placeholder="127.0.0.1" mono w={2} />
                          <Field
                            label={t('modals.tunnelProxyPort')}
                            value={dbProxyPort}
                            onChange={setDbProxyPort}
                            placeholder={dbTransportMode === 'socks5' ? '1080' : '8080'}
                            numeric
                            mono
                            w={0.8}
                          />
                        </div>
                        <div className="row gap10">
                          <Field label={t('modals.tunnelProxyUser')} value={dbProxyUser} onChange={setDbProxyUser} placeholder="username" mono />
                          <label className="col" style={{ gap: 5, flex: 1 }}>
                            <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.tunnelProxyPassword')}</span>
                            <div className="conn-input-with-icon">
                              <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                              <input
                                type="password"
                                value={dbProxyPassword}
                                onChange={e => setDbProxyPassword(e.target.value)}
                                placeholder={t('modals.fieldPasswordPlaceholder')}
                                className="mono"
                              />
                            </div>
                          </label>
                        </div>
                      </div>
                    )}

                    {/* Real-time dynamic route preview (ZERO hardcoded 10.0.4.2) */}
                    <div className="col" style={{ gap: 5 }}>
                      <span style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                        {t('modals.tunnelRoutePreview')}
                      </span>
                      <div className="route-box mono" data-testid="transport-route-preview">
                        <span className="route-node">
                          <Icon name="monitor" size={13} />
                          <span>{routePreview.local}</span>
                        </span>
                        <span className="route-line" />
                        <span className="route-node">
                          <Icon name="shield" size={13} />
                          <span>{routePreview.via}</span>
                        </span>
                        <span className="route-line" />
                        <span className="route-node">
                          <Icon name="database" size={13} />
                          <span>{routePreview.target}</span>
                        </span>
                      </div>
                    </div>

                    {/* Test transport button + inline TOFU trust action */}
                    <div className="row gap10" style={{ alignItems: 'center', flexWrap: 'wrap' }}>
                      <button
                        type="button"
                        data-testid="btn-test-transport"
                        className="btn btn-secondary sm"
                        disabled={transportTesting}
                        onClick={() => { void handleTestTransport() }}
                      >
                        {transportTesting ? (
                          <><Icon name="loader" size={14} className="spin" /> {t('modals.testingTransport')}</>
                        ) : transportTestResult?.ok ? (
                          <><Icon name="circle-check" size={14} style={{ color: 'var(--signal-green)' }} /> {t('modals.testTransportPassed', { latency: transportTestResult.latencyMs })}</>
                        ) : transportTestError ? (
                          <><Icon name="alert-triangle" size={14} style={{ color: 'var(--danger-fg)' }} /> {t('modals.testTransportFailed')}</>
                        ) : (
                          <><Icon name="zap" size={14} /> {t('modals.testTransport')}</>
                        )}
                      </button>
                      {transportTestResult?.hostKeyFingerprint && (
                        <span className="mono ell" style={{ fontSize: 10.5, color: 'var(--text-faint)' }}>
                          {transportTestResult.hostKeyFingerprint}
                        </span>
                      )}
                    </div>

                    {transportTestError && (
                      <div className="col gap6" style={{ fontSize: 12, color: 'var(--danger-fg)' }}>
                        <span>{transportTestError}</span>
                        {pendingHostKey && (
                          <div className="row gap8" style={{ alignItems: 'center' }}>
                            <span className="mono" style={{ fontSize: 11, color: 'var(--text-secondary)' }}>
                              {pendingHostKey.hostPort} · {pendingHostKey.fingerprint}
                            </span>
                            <button
                              type="button"
                              className="btn btn-secondary sm"
                              onClick={() => {
                                const fp = pendingHostKey.fingerprint
                                setDbTrustHostKey(fp)
                                void handleTestTransport(fp)
                              }}
                            >
                              <Icon name="shield" size={13} /> {t('modals.hostKeyTrustRetry')}
                            </button>
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                )}
              </div>
            </div>
          )}

          {/* ==================== DB TAB 3: SSL / TLS ==================== */}
          {kind === 'db' && !isFileDb && dbTab === 'ssl' && (
            <div className="col gap12">
              <label className="row" style={{ gap: 8, alignItems: 'center', cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  data-testid="ssl-enable-checkbox"
                  checked={dbSsl}
                  onChange={e => setDbSsl(e.target.checked)}
                  aria-label={t('modals.fieldSsl')}
                  style={{ cursor: 'pointer' }}
                />
                <span style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--text-primary)' }}>{t('modals.fieldSsl')}</span>
              </label>
              {dbSsl ? (
                <div className="col gap10">
                  <div className="row gap10">
                    <label className="col" style={{ gap: 5, flex: 1 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldSslMode')}</span>
                      <select
                        data-testid="ssl-mode-select"
                        aria-label={t('modals.fieldSslMode')}
                        value={dbSslMode}
                        onChange={e => handleSslModeChange(e.target.value)}
                        style={{
                          height: 36,
                          padding: '0 28px 0 10px',
                          borderRadius: 10,
                          border: '1px solid var(--border-hairline-alt)',
                          backgroundColor: 'var(--surface-sunken)',
                          fontSize: 13,
                          color: 'var(--text-primary)',
                          outline: 'none',
                        }}
                      >
                        <option value="verify-full">verify-full</option>
                        <option value="verify-ca">verify-ca</option>
                        <option value="require">require</option>
                        <option value="prefer">prefer</option>
                        <option value="disable">disable</option>
                      </select>
                    </label>
                    <label className="col" style={{ gap: 5, flex: 1 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldCaCert')}</span>
                      <input
                        data-testid="ssl-ca-cert-input"
                        value={dbCaCertPath}
                        onChange={e => setDbCaCertPath(e.target.value)}
                        disabled={dbSslMode === 'disable' || webMode}
                        placeholder={t('modals.fieldCaCertPlaceholder')}
                        className="mono"
                        style={{
                          height: 36,
                          padding: '0 12px',
                          borderRadius: 10,
                          border: '1px solid var(--border-hairline-alt)',
                          backgroundColor: 'var(--surface-sunken)',
                          fontSize: 12.5,
                          color: 'var(--text-primary)',
                          outline: 'none',
                          opacity: dbSslMode === 'disable' || webMode ? 0.55 : 1,
                        }}
                      />
                    </label>
                  </div>

                  <div className="row gap10">
                    <label className="col" style={{ gap: 5, flex: 1 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldClientCert')}</span>
                      <input
                        data-testid="ssl-client-cert-input"
                        value={dbClientCertPath}
                        onChange={e => setDbClientCertPath(e.target.value)}
                        disabled={dbSslMode === 'disable' || webMode || isSqlServer}
                        placeholder="/path/to/client.crt"
                        className="mono"
                        style={{
                          height: 36,
                          padding: '0 12px',
                          borderRadius: 10,
                          border: '1px solid var(--border-hairline-alt)',
                          backgroundColor: 'var(--surface-sunken)',
                          fontSize: 12.5,
                          color: 'var(--text-primary)',
                          outline: 'none',
                          opacity: dbSslMode === 'disable' || webMode || isSqlServer ? 0.55 : 1,
                        }}
                      />
                    </label>
                    <label className="col" style={{ gap: 5, flex: 1 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldClientKey')}</span>
                      <input
                        data-testid="ssl-client-key-input"
                        value={dbClientKeyPath}
                        onChange={e => setDbClientKeyPath(e.target.value)}
                        disabled={dbSslMode === 'disable' || webMode || isSqlServer}
                        placeholder="/path/to/client.key"
                        className="mono"
                        style={{
                          height: 36,
                          padding: '0 12px',
                          borderRadius: 10,
                          border: '1px solid var(--border-hairline-alt)',
                          backgroundColor: 'var(--surface-sunken)',
                          fontSize: 12.5,
                          color: 'var(--text-primary)',
                          outline: 'none',
                          opacity: dbSslMode === 'disable' || webMode || isSqlServer ? 0.55 : 1,
                        }}
                      />
                    </label>
                  </div>

                  {isSqlServer && (
                    <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                      {t('modals.sqlserverMtlsUnsupported')}
                    </div>
                  )}
                  {webMode && (
                    <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                      {t('modals.webCertPathDisabled')}
                    </div>
                  )}

                  <div className="col gap4">
                    <label className="row" style={{ gap: 8, alignItems: 'center', cursor: dbSslMode === 'disable' ? 'not-allowed' : 'pointer' }}>
                      <input
                        type="checkbox"
                        data-testid="ssl-no-verify-checkbox"
                        checked={dbSslNoVerify}
                        disabled={dbSslMode === 'disable'}
                        onChange={e => handleSslNoVerifyChange(e.target.checked)}
                        aria-label={t('modals.fieldSslNoVerify')}
                        style={{ cursor: dbSslMode === 'disable' ? 'not-allowed' : 'pointer' }}
                      />
                      <span style={{ fontSize: 12, color: 'var(--text-secondary)' }}>{t('modals.fieldSslNoVerify')}</span>
                    </label>
                    <span style={{ fontSize: 10.5, color: 'var(--text-faint)', paddingLeft: 23 }}>
                      {t('modals.fieldSslNoVerifyHint')}
                    </span>
                  </div>
                </div>
              ) : (
                <div style={{ padding: '12px 14px', borderRadius: 10, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)', fontSize: 12, color: 'var(--text-tertiary)' }}>
                  {t('modals.sslDisabledHint')}
                </div>
              )}
            </div>
          )}

          {/* ==================== DB TAB 4: SAFETY & TIMEOUTS ==================== */}
          {kind === 'db' && dbTab === 'safety' && (
            <div className="col gap12" data-testid="safety-tab-panel">
              <div className="row gap10">
                <div
                  className="row"
                  style={{
                    flex: 1,
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    padding: '10px 12px',
                    borderRadius: 10,
                    border: '1px solid var(--border-hairline)',
                    background: 'var(--surface-subtle)',
                  }}
                >
                  <div className="col" style={{ gap: 2 }}>
                    <span style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--text-primary)' }}>{t('modals.safetyProdLabel')}</span>
                    <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t('modals.safetyProdHint')}</span>
                  </div>
                  <div data-testid="toggle-is-production">
                    <Toggle
                      on={dbIsProduction}
                      accent
                      ariaLabel={t('modals.safetyProdLabel')}
                      onChange={checked => {
                        setDbIsProduction(checked)
                        if (checked && !dbWatermark) setDbWatermark(true)
                      }}
                    />
                  </div>
                </div>
                <div
                  className="row"
                  style={{
                    flex: 1,
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    padding: '10px 12px',
                    borderRadius: 10,
                    border: '1px solid var(--border-hairline)',
                    background: 'var(--surface-subtle)',
                  }}
                >
                  <div className="col" style={{ gap: 2 }}>
                    <span style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--text-primary)' }}>{t('modals.safetyReadOnlyLabel')}</span>
                    <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t('modals.safetyReadOnlyHint')}</span>
                  </div>
                  <div data-testid="toggle-read-only">
                    <Toggle on={dbReadOnly} accent ariaLabel={t('modals.safetyReadOnlyLabel')} onChange={setDbReadOnly} />
                  </div>
                </div>
              </div>

              <div className="row gap10">
                <div
                  className="row"
                  style={{
                    flex: 1,
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    padding: '10px 12px',
                    borderRadius: 10,
                    border: '1px solid var(--border-hairline)',
                    background: 'var(--surface-subtle)',
                  }}
                >
                  <div className="col" style={{ gap: 2 }}>
                    <span style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--text-primary)' }}>{t('modals.safetyWatermarkLabel')}</span>
                    <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t('modals.safetyWatermarkHint')}</span>
                  </div>
                  <div data-testid="toggle-watermark">
                    <Toggle on={dbWatermark} accent ariaLabel={t('modals.safetyWatermarkLabel')} onChange={setDbWatermark} />
                  </div>
                </div>
                {!isFileDb && (
                  <div
                    className="row"
                    style={{
                      flex: 1,
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      padding: '10px 12px',
                      borderRadius: 10,
                      border: '1px solid var(--border-hairline)',
                      background: 'var(--surface-subtle)',
                    }}
                  >
                    <div className="col" style={{ gap: 2 }}>
                      <span style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--text-primary)' }}>{t('modals.safetySavePasswordLabel')}</span>
                      <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t('modals.safetySavePasswordHint')}</span>
                    </div>
                    <div data-testid="toggle-save-password">
                      <Toggle on={dbSavePassword} accent ariaLabel={t('modals.safetySavePasswordLabel')} onChange={setDbSavePassword} />
                    </div>
                  </div>
                )}
              </div>

              <div className="row gap10">
                <Field label={t('modals.safetyQueryTimeout')} value={dbQueryTimeout} onChange={setDbQueryTimeout} placeholder="30" numeric mono />
                <Field label={t('modals.safetyWriteTimeout')} value={dbWriteTimeout} onChange={setDbWriteTimeout} placeholder="30" numeric mono />
                <Field label={t('modals.safetyTxTimeout')} value={dbManualTxTimeout} onChange={setDbManualTxTimeout} placeholder="300" numeric mono />
              </div>

              <div className="row gap10">
                <Field label={t('modals.safetyConnectTimeout')} value={dbConnectTimeout} onChange={setDbConnectTimeout} placeholder="15" numeric mono />
                <Field label={t('modals.safetyIdleDisconnect')} value={dbIdleDisconnect} onChange={setDbIdleDisconnect} placeholder="1800" numeric mono />
                <Field label={t('modals.safetyKeepalive')} value={dbKeepaliveInterval} onChange={setDbKeepaliveInterval} placeholder="60" numeric mono />
              </div>

              <Field
                label={t('modals.safetyProdDatabases')}
                value={dbProdDatabases}
                onChange={setDbProdDatabases}
                placeholder={t('modals.safetyProdDatabasesPlaceholder')}
                mono
              />

              <Field
                label={t('modals.safetyVisiblePatterns')}
                value={dbVisiblePatterns}
                onChange={setDbVisiblePatterns}
                placeholder={t('modals.safetyVisiblePatternsPlaceholder')}
                mono
              />

              <TextAreaField
                label={t('modals.safetyInitScript')}
                value={dbInitScript}
                onChange={setDbInitScript}
                placeholder={t('modals.safetyInitScriptPlaceholder')}
              />
            </div>
          )}

          {/* DB-level connect / test errors visible regardless of active DB tab */}
          {kind === 'db' && (dbError || dbTestError) && (
            <div className="col gap6" style={{ marginTop: 10 }}>
              {dbError && <span style={{ fontSize: 12, color: 'var(--danger-fg)' }}>{dbError}</span>}
              {dbTestError && <span style={{ fontSize: 12, color: 'var(--danger-fg)' }}>{dbTestError}</span>}
            </div>
          )}

          {/* ==================== HOST / TERMINAL MODE (NO SUB-TABS) ==================== */}
          {kind === 'host' && (
            <div className="col gap12">
              <div className="col" style={{ gap: 6 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.protocol')}</span>
                <Segmented value={proto} onChange={setProto} options={PROTOS.map(p => ({ value: p.id, label: p.label }))} />
              </div>

              {proto === 'serial' && (
                <div className="row gap10">
                  <label className="col" style={{ gap: 5, flex: 2 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.serialPort')}</span>
                    <input
                      key={`sp-${serialPorts.length}`}
                      ref={serialPortRef}
                      list="catio-serial-ports"
                      defaultValue={editHost?.serialPort ?? serialPorts[0] ?? ''}
                      placeholder="COM3 / /dev/ttyUSB0"
                      className="mono"
                      style={{
                        height: 36,
                        padding: '0 10px',
                        borderRadius: 10,
                        border: '1px solid var(--border-hairline-alt)',
                        backgroundColor: 'var(--surface-sunken)',
                        fontSize: 13,
                        color: 'var(--text-primary)',
                        outline: 'none',
                      }}
                    />
                    <datalist id="catio-serial-ports">{serialPorts.map(p => <option key={p} value={p} />)}</datalist>
                  </label>
                  <label className="col" style={{ gap: 5, flex: 1 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.serialBaud')}</span>
                    <select
                      value={baud}
                      onChange={e => setBaud(e.target.value)}
                      aria-label={t('modals.serialBaud')}
                      style={{
                        height: 36,
                        padding: '0 28px 0 10px',
                        borderRadius: 10,
                        border: '1px solid var(--border-hairline-alt)',
                        backgroundColor: 'var(--surface-sunken)',
                        fontSize: 13,
                        color: 'var(--text-primary)',
                        outline: 'none',
                        cursor: 'pointer',
                      }}
                    >
                      {['9600', '19200', '38400', '57600', '115200', '230400', '460800', '921600'].map(b => (
                        <option key={b} value={b}>{b}</option>
                      ))}
                    </select>
                  </label>
                </div>
              )}

              <div className="row gap10">
                <Field key={`name-${kind}`} label={t('modals.fieldName')} value={editHost ? editHost.name : ''} w={1.4} inputRef={nameRef} />
                <label className="col" style={{ gap: 5, flex: 1 }}>
                  <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldGroup')}</span>
                  <select
                    value={group}
                    onChange={e => setGroup(e.target.value)}
                    aria-label={t('modals.fieldGroup')}
                    style={{
                      height: 36,
                      padding: '0 28px 0 10px',
                      borderRadius: 10,
                      border: '1px solid var(--border-hairline-alt)',
                      backgroundColor: 'var(--surface-sunken)',
                      fontSize: 13,
                      color: 'var(--text-primary)',
                      outline: 'none',
                      cursor: 'pointer',
                    }}
                  >
                    <option value="">{t('modals.groupNone')}</option>
                    {groups.map(g => <option key={g.id} value={g.id}>{g.name}</option>)}
                  </select>
                </label>
              </div>

              {proto !== 'local' && proto !== 'serial' && (
                <div className="row gap10">
                  <Field key={`host-${kind}`} label={t('modals.fieldHost')} value={editHost ? editHost.host : ''} mono w={2} inputRef={hostRef} onInput={recomputeCanTest} />
                  {proto !== 'mosh' && (
                    <Field key={`port-${kind}`} label={t('modals.fieldPort')} value={editHost ? String(editHost.port) : '22'} numeric mono w={0.8} inputRef={portRef} />
                  )}
                </div>
              )}

              {proto !== 'local' && proto !== 'serial' && proto !== 'telnet' && (
                <div className="row gap10">
                  <Field key={`user-${kind}`} label={t('modals.fieldUsername')} value={editHost ? editHost.user : ''} mono inputRef={userRef} onInput={recomputeCanTest} />
                  {proto !== 'mosh' && (
                    authMethod === 'password' ? (
                      <label className="col" style={{ gap: 5, flex: 1 }}>
                        <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldPassword')}</span>
                        <div className="conn-input-with-icon">
                          <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                          <input type="password" value={secret} onChange={e => setSecret(e.target.value)} placeholder={t('modals.fieldPassword')} className="mono" />
                        </div>
                      </label>
                    ) : (
                      <label className="col" style={{ gap: 5, flex: 1 }}>
                        <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldPassphrase')}</span>
                        <div className="conn-input-with-icon">
                          <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                          <input type="password" value={secret} onChange={e => setSecret(e.target.value)} placeholder={t('modals.fieldPassphrasePlaceholder')} className="mono" />
                        </div>
                      </label>
                    )
                  )}
                </div>
              )}

              {!credentialStorageEnabled && (proto === 'ssh' || proto === 'vnc') && (
                <div
                  role="note"
                  className="row gap6"
                  style={{
                    alignItems: 'flex-start',
                    padding: '8px 10px',
                    borderRadius: 10,
                    border: '1px solid color-mix(in srgb, var(--signal-amber) 38%, var(--border-hairline))',
                    background: 'color-mix(in srgb, var(--signal-amber) 9%, var(--surface-card))',
                    color: 'var(--text-secondary)',
                    fontSize: 11,
                    lineHeight: 1.5,
                  }}
                >
                  <Icon name="shield" size={13} style={{ flex: 'none', marginTop: 2 }} />
                  <span className="grow">{t('modals.credentialStorageDisabled')}</span>
                  {onOpenSecuritySettings && (
                    <button
                      type="button"
                      onClick={onOpenSecuritySettings}
                      style={{ flex: 'none', padding: 0, background: 'none', color: 'var(--accent-primary)', fontSize: 11, fontWeight: 700, textDecoration: 'underline', textUnderlineOffset: 2 }}
                    >
                      {t('modals.openSecuritySettings')}
                    </button>
                  )}
                </div>
              )}

              {proto === 'ssh' && (
                <>
                  <TextAreaField
                    key={`notes-${kind}`}
                    label={t('modals.fieldNotes')}
                    defaultValue={editHost?.notes ?? ''}
                    inputRef={notesRef}
                    placeholder={t('modals.fieldNotesPlaceholder')}
                  />

                  <div className="col gap10">
                    <div className="col" style={{ gap: 6 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.authMethod')}</span>
                      <Segmented
                        value={authMethod}
                        onChange={v => setAuthMethod(v as AuthMethod['method'])}
                        options={[
                          { value: 'password', label: t('modals.authPassword') },
                          { value: 'keyFile', label: t('modals.authKeyFile') },
                        ]}
                      />
                    </div>
                    {authMethod === 'keyFile' && (
                      <>
                        <div className="col" style={{ gap: 5 }}>
                          <label htmlFor="ssh-key-path" style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.keyPath')}</label>
                          <div className="row gap8" style={{ alignItems: 'center' }}>
                            <input
                              id="ssh-key-path"
                              value={keyPath}
                              onChange={e => setKeyPath(e.target.value)}
                              placeholder={t('modals.keyPathPlaceholder')}
                              className="mono"
                              style={{
                                flex: 1,
                                minWidth: 0,
                                height: 36,
                                padding: '0 12px',
                                borderRadius: 10,
                                border: '1px solid var(--border-hairline-alt)',
                                backgroundColor: 'var(--surface-sunken)',
                                fontSize: 13,
                                color: 'var(--text-primary)',
                                outline: 'none',
                              }}
                            />
                            {isTauri() && (
                              <button type="button" className="btn btn-secondary" onClick={() => { void pickKeyFile(setKeyPath) }} style={{ height: 36, flex: 'none' }}>
                                <Icon name="folder-open" size={14} /> {t('modals.chooseKeyFile')}
                              </button>
                            )}
                          </div>
                        </div>
                        <label className="col" style={{ gap: 5 }}>
                          <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.fieldSecondFactor')}</span>
                          <div className="conn-input-with-icon">
                            <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                            <input
                              type="password"
                              value={secondFactor}
                              onChange={e => setSecondFactor(e.target.value)}
                              placeholder={t('modals.fieldSecondFactorPlaceholder')}
                              className="mono"
                            />
                          </div>
                        </label>
                      </>
                    )}
                  </div>

                  {/* Host ProxyJump card */}
                  <div style={{ border: '1px solid var(--border-hairline)', borderRadius: 14, overflow: 'hidden' }}>
                    <div className="row" style={{ justifyContent: 'space-between', padding: '12px 14px', background: hostJumpOn ? 'var(--accent-soft-alt)' : 'var(--surface-subtle)' }}>
                      <div className="row gap10">
                        <div className="icon-badge" style={{ width: 32, height: 32, borderRadius: 9, background: 'var(--surface-card)', color: hostJumpOn ? 'var(--accent-primary)' : 'var(--text-tertiary)' }}>
                          <Icon name="link" size={16} />
                        </div>
                        <div className="col" style={{ lineHeight: 1.3 }}>
                          <span style={{ fontSize: 13, fontWeight: 600 }}>{t('modals.tunnelProxyTitle')}</span>
                          <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t('modals.tunnelProxySub')}</span>
                        </div>
                      </div>
                      <Toggle on={hostJumpOn} onChange={setHostJumpOn} accent />
                    </div>
                    {hostJumpOn && (
                      <div className="col gap10" style={{ padding: 14, borderTop: '1px solid var(--border-hairline)' }}>
                        <div className="row gap10">
                          <Field
                            label={t('modals.proxyJumpHost')}
                            value={editHost?.jump?.host ?? ''}
                            placeholder="bastion.example.com"
                            mono
                            w={2}
                            inputRef={jumpHostRef}
                            onInput={e => setJumpHostPreview((e.currentTarget.value || '').trim())}
                          />
                          <Field label={t('modals.fieldPort')} value={String(editHost?.jump?.port ?? 22)} mono w={0.8} inputRef={jumpPortRef} />
                        </div>
                        <div className="row gap10">
                          <Field label={t('modals.proxyJumpUser')} value={editHost?.jump?.user ?? ''} placeholder="ec2-user" mono inputRef={jumpUserRef} />
                          <label className="col" style={{ gap: 5, flex: 1 }}>
                            <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.proxyJumpSecret')}</span>
                            <div className="conn-input-with-icon">
                              <Icon name="lock" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                              <input
                                type="password"
                                value={jumpSecret}
                                onChange={e => setJumpSecret(e.target.value)}
                                placeholder={t('modals.proxyJumpSecret')}
                                aria-label={t('modals.proxyJumpSecret')}
                                className="mono"
                              />
                            </div>
                          </label>
                        </div>
                        <div className="col" style={{ gap: 6 }}>
                          <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.authMethod')}</span>
                          <Segmented
                            value={jumpAuthMethod}
                            onChange={v => setJumpAuthMethod(v as AuthMethod['method'])}
                            options={[
                              { value: 'password', label: t('modals.authPassword') },
                              { value: 'keyFile', label: t('modals.authKeyFile') },
                            ]}
                          />
                        </div>
                        {jumpAuthMethod === 'keyFile' && (
                          <div className="col" style={{ gap: 5 }}>
                            <label htmlFor="ssh-jump-key-path" style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('modals.keyPath')}</label>
                            <div className="row gap8" style={{ alignItems: 'center' }}>
                              <input
                                id="ssh-jump-key-path"
                                value={jumpKeyPath}
                                onChange={e => setJumpKeyPath(e.target.value)}
                                placeholder={t('modals.keyPathPlaceholder')}
                                className="mono"
                                style={{
                                  flex: 1,
                                  minWidth: 0,
                                  height: 36,
                                  padding: '0 12px',
                                  borderRadius: 10,
                                  border: '1px solid var(--border-hairline-alt)',
                                  backgroundColor: 'var(--surface-sunken)',
                                  fontSize: 13,
                                  color: 'var(--text-primary)',
                                  outline: 'none',
                                }}
                              />
                              {isTauri() && (
                                <button type="button" className="btn btn-secondary" onClick={() => { void pickKeyFile(setJumpKeyPath) }} style={{ height: 36, flex: 'none' }}>
                                  <Icon name="folder-open" size={14} /> {t('modals.chooseKeyFile')}
                                </button>
                              )}
                            </div>
                          </div>
                        )}
                        <div className="row gap8" style={{ padding: '8px 10px', background: 'var(--surface-sunken)', borderRadius: 10 }}>
                          <Icon name="git-commit" size={13} style={{ color: 'var(--text-faint)' }} />
                          <span className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                            localhost → {jumpHostPreview || 'bastion'} → {targetHostPreview || 'target'}
                          </span>
                        </div>
                      </div>
                    )}
                  </div>
                </>
              )}
            </div>
          )}
        </div>

        {/* footer */}
        <div
          className="row"
          style={{
            justifyContent: 'space-between',
            padding: '14px 20px',
            borderTop: '1px solid var(--border-hairline)',
            background: 'var(--surface-card)',
          }}
        >
          {kind === 'db' ? (
            <button
              type="button"
              className="btn btn-secondary"
              onClick={handleTestConnection}
              disabled={dbTesting || (isFileDb && !dbHost.trim()) || (isCustomJdbc && (webMode || !dbCustomJdbcUrl.trim()))}
            >
              {dbTesting ? (
                <><Icon name="zap" size={15} /> {t('modals.testing')}</>
              ) : dbTested && dbTestResult ? (
                <>
                  <Icon name="circle-check" size={15} style={{ color: 'var(--signal-green)' }} />
                  {t('modals.testPassed', { version: shortVersion(dbTestResult.version), latency: dbTestResult.latencyMs })}
                </>
              ) : dbTestError ? (
                <><Icon name="alert-triangle" size={15} style={{ color: 'var(--danger-fg)' }} /> {t('modals.testFailed')}</>
              ) : (
                <><Icon name="zap" size={15} /> {t('modals.testConnection')}</>
              )}
            </button>
          ) : proto === 'ssh' ? (
            <button
              type="button"
              className="btn btn-secondary"
              onClick={runTest}
              disabled={testing || !sshCanTest}
              title={!testResult?.ok ? (testResult?.error ?? undefined) : undefined}
              style={{ maxWidth: 360, opacity: testing || !sshCanTest ? 0.55 : 1, cursor: testing || !sshCanTest ? 'not-allowed' : 'pointer' }}
            >
              {testing ? (
                <><Icon name="loader" size={15} className="spin" /> {t('modals.testing')}</>
              ) : testResult ? (
                testResult.ok ? (
                  <>
                    <Icon name="circle-check" size={15} style={{ color: 'var(--signal-green)' }} />
                    <span style={{ color: 'var(--signal-green)' }}>{t('modals.testOk')} · {testResult.latencyMs}ms</span>
                  </>
                ) : (
                  <>
                    <Icon name="alert-triangle" size={15} style={{ color: 'var(--danger-fg)', flex: 'none' }} />
                    <span style={{ color: 'var(--danger-fg)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                      {t('modals.testFail')} · {
                        testResult.errorKind === 'PassphraseRequired'
                          ? t('modals.testErrPassphraseRequired')
                          : testResult.errorKind === 'AdditionalAuthRequired'
                            ? t('modals.testErrAdditionalAuthRequired')
                            : testResult.error
                      }
                    </span>
                  </>
                )
              ) : (
                <><Icon name="zap" size={15} /> {t('modals.testConn')}</>
              )}
            </button>
          ) : <span />}

          <div className="row gap8">
            <Btn variant="ghost" onClick={onClose}>{t('modals.cancel')}</Btn>
            {kind === 'db' ? (
              <>
                {isEdit && isEditedDbActive && onReconnectDb && (
                  <Btn variant="secondary" onClick={() => { void handleDbSave(true) }} disabled={dbConnecting || (isFileDb && !dbHost.trim()) || (isCustomJdbc && (webMode || !dbCustomJdbcUrl.trim()))}>
                    {t('modals.saveAndReconnect')}
                  </Btn>
                )}
                <Btn variant="primary" icon="check" onClick={() => { void handleDbSave(false) }} disabled={dbConnecting || (isFileDb && !dbHost.trim()) || (isCustomJdbc && (webMode || !dbCustomJdbcUrl.trim()))}>
                  {dbConnecting ? t('modals.connecting') ?? 'Connecting…' : isEdit ? t('modals.save') : t('modals.saveAndConnect')}
                </Btn>
              </>
            ) : (
              <Btn variant="primary" icon="check" onClick={handleSave}>
                {isEdit
                  ? t('modals.save')
                  : (proto !== 'ssh' && proto !== 'rdp' && proto !== 'vnc' ? t('modals.connect') : t('modals.saveAndConnect'))}
              </Btn>
            )}
          </div>
        </div>
      </div>

      {dbConnecting && <ConnectingOverlay name={dbName || dbHost} />}

      {showImport && (
        <ImportConnectionsModal
          onClose={() => setShowImport(false)}
          onImported={() => { setShowImport(false); onClose() }}
        />
      )}
    </div>
  )
}
