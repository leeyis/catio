import type { AuthMethod, JumpConfig } from '../services/ssh'
import type { ConnectionProfile } from './connections'
import type { DbTransportConfig } from '../services/db'

export type DbTransportMode = 'direct' | 'sshTunnel' | 'socks5' | 'httpProxy'
export type SshTunnelSource = 'reuse' | 'inline'

/** Non-secret jump hop saved on a DB SSH tunnel profile. Secrets are NEVER stored here. */
export interface DbSshJumpProfile {
  host: string
  port: number
  user: string
  auth: AuthMethod
}

/**
 * Non-secret persisted transport config attached to `DbProfile`.
 * Passwords, passphrases, private key PEMs, 2FA codes, and proxy passwords are NEVER persisted.
 */
export interface DbTunnelProfile {
  mode: DbTransportMode
  /** For `mode === 'sshTunnel'`: reuse a saved Vault SSH host or enter inline SSH parameters. */
  source?: SshTunnelSource
  /** Referenced Vault SSH host profile id (when `source === 'reuse'`). */
  sshHostId?: string
  /** Inline SSH bastion host/port/user/auth (when `source === 'inline'`). */
  host?: string
  port?: number
  user?: string
  auth?: AuthMethod
  /** Optional inline ProxyJump hop (non-secret). */
  jump?: DbSshJumpProfile
  /** Desktop-only ProxyCommand template (rejected in Web Server mode). */
  proxyCommand?: string
  /** Optional local bind port (0 = ephemeral OS port; forced to 0 in Web Server mode). */
  localPort?: number
  /** Proxy endpoint & optional username for `socks5` / `httpProxy` (NEVER proxy password). */
  proxyHost?: string
  proxyPort?: number
  proxyUsername?: string
}

/** Transient in-memory secrets supplied at connect/test time (never persisted). */
export interface TransportRuntimeSecrets {
  sshSecret?: string
  sshSecondFactor?: string
  jumpSecret?: string
  proxyPassword?: string
  trustHostKey?: string
  trustJumpHostKey?: string
}

export interface VaultHostSummary {
  id: string
  name: string
  host: string
  port: number
}

export interface TransportRoutePreview {
  local: string
  via: string
  target: string
}

function sanitizeAuth(raw: unknown): AuthMethod {
  if (raw && typeof raw === 'object') {
    const obj = raw as Record<string, unknown>
    if (obj.method === 'keyFile' && typeof obj.path === 'string' && obj.path.trim()) {
      return { method: 'keyFile', path: obj.path.trim() }
    }
  }
  return { method: 'password' }
}

function sanitizeJump(raw: unknown): DbSshJumpProfile | undefined {
  if (!raw || typeof raw !== 'object') return undefined
  const obj = raw as Record<string, unknown>
  const host = typeof obj.host === 'string' ? obj.host.trim() : ''
  if (!host) return undefined
  const port = typeof obj.port === 'number' && obj.port > 0 ? obj.port : Number(obj.port) || 22
  const user = typeof obj.user === 'string' ? obj.user.trim() : ''
  return { host, port, user, auth: sanitizeAuth(obj.auth) }
}

/**
 * Strip all secret fields (`secret`, `password`, `secondFactor`, `privateKey`,
 * `passphrase`, `trustHostKey`, `trustJumpHostKey`) and normalize a transport profile
 * before persisting to localStorage / server `user_store`.
 */
export function sanitizeTunnelProfile(raw: unknown): DbTunnelProfile | undefined {
  if (!raw || typeof raw !== 'object') return undefined
  const obj = raw as Record<string, unknown>
  const mode = obj.mode
  if (mode !== 'sshTunnel' && mode !== 'socks5' && mode !== 'httpProxy') {
    return undefined
  }
  const localPort =
    typeof obj.localPort === 'number' && obj.localPort > 0 && obj.localPort <= 65535
      ? Math.trunc(obj.localPort)
      : undefined

  if (mode === 'sshTunnel') {
    const source: SshTunnelSource = obj.source === 'inline' ? 'inline' : 'reuse'
    const sshHostId = typeof obj.sshHostId === 'string' && obj.sshHostId.trim() ? obj.sshHostId.trim() : undefined
    const host = typeof obj.host === 'string' && obj.host.trim() ? obj.host.trim() : undefined
    const port = typeof obj.port === 'number' && obj.port > 0 ? Math.trunc(obj.port) : undefined
    const user = typeof obj.user === 'string' && obj.user.trim() ? obj.user.trim() : undefined
    const auth = obj.auth ? sanitizeAuth(obj.auth) : undefined
    const jump = sanitizeJump(obj.jump)
    const proxyCommand =
      typeof obj.proxyCommand === 'string' && obj.proxyCommand.trim()
        ? obj.proxyCommand.trim()
        : undefined
    return {
      mode: 'sshTunnel',
      source,
      ...(sshHostId ? { sshHostId } : {}),
      ...(host ? { host } : {}),
      ...(port ? { port } : {}),
      ...(user ? { user } : {}),
      ...(auth ? { auth } : {}),
      ...(jump ? { jump } : {}),
      ...(proxyCommand ? { proxyCommand } : {}),
      ...(localPort ? { localPort } : {}),
    }
  }

  const proxyHost = typeof obj.proxyHost === 'string' && obj.proxyHost.trim() ? obj.proxyHost.trim() : undefined
  const proxyPort =
    typeof obj.proxyPort === 'number' && obj.proxyPort > 0
      ? Math.trunc(obj.proxyPort)
      : undefined
  const proxyUsername =
    typeof obj.proxyUsername === 'string' && obj.proxyUsername.trim()
      ? obj.proxyUsername.trim()
      : undefined
  return {
    mode,
    ...(proxyHost ? { proxyHost } : {}),
    ...(proxyPort ? { proxyPort } : {}),
    ...(proxyUsername ? { proxyUsername } : {}),
    ...(localPort ? { localPort } : {}),
  }
}

export function hasActiveTransport(profile?: DbTunnelProfile): boolean {
  return !!profile && profile.mode !== 'direct'
}

/**
 * Compute live dynamic route hops (`local → via → target`).
 * Unfilled target host renders `<host>:<port>` — NEVER a hardcoded demo IP like `10.0.4.2`.
 */
export function buildTransportRoutePreview(
  profile: DbTunnelProfile | undefined,
  targetHost: string,
  targetPort: string | number | undefined,
  vaultHosts: VaultHostSummary[],
): TransportRoutePreview {
  const cleanHost = targetHost.trim() || '<host>'
  const cleanPort =
    targetPort !== undefined && String(targetPort).trim() !== ''
      ? String(targetPort).trim()
      : '<port>'
  const target = `${cleanHost}:${cleanPort}`
  const local = profile?.localPort && profile.localPort > 0
    ? `127.0.0.1:${profile.localPort}`
    : '127.0.0.1:auto'

  if (!profile || profile.mode === 'direct') {
    return { local, via: 'direct', target }
  }

  if (profile.mode === 'sshTunnel') {
    if (profile.source !== 'inline') {
      const matched = vaultHosts.find(h => h.id === profile.sshHostId) ?? vaultHosts[0]
      const via = matched ? `${matched.name}:${matched.port || 22}` : '<bastion>:22'
      return { local, via, target }
    }
    const inlineHost = profile.host?.trim() || '<bastion>'
    const inlinePort = profile.port || 22
    const hop = profile.jump?.host?.trim()
      ? `${profile.jump.host.trim()}:${profile.jump.port || 22} → ${inlineHost}:${inlinePort}`
      : `${inlineHost}:${inlinePort}`
    return { local, via: hop, target }
  }

  const label = profile.mode === 'socks5' ? 'SOCKS5' : 'HTTP'
  const defaultProxyPort = profile.mode === 'socks5' ? 1080 : 8080
  const pHost = profile.proxyHost?.trim() || '<proxy>'
  const pPort = profile.proxyPort || defaultProxyPort
  return { local, via: `${label} ${pHost}:${pPort}`, target }
}

/**
 * Assemble a runtime wire `DbTransportConfig` (including in-memory secrets and resolved
 * Vault SSH host details) at connect / test time.
 */
export function buildRuntimeTransportConfig(
  profile: DbTunnelProfile | undefined,
  secrets: TransportRuntimeSecrets = {},
  vaultHosts: ConnectionProfile[] = [],
  options: { isServerMode?: boolean } = {},
): DbTransportConfig | undefined {
  if (!profile || profile.mode === 'direct') return undefined

  if (profile.mode === 'sshTunnel') {
    const reuse = profile.source !== 'inline'
    const vaultHost = reuse
      ? vaultHosts.find(h => h.id === profile.sshHostId)
      : undefined
    const host = (reuse ? vaultHost?.host : profile.host)?.trim() ?? ''
    const port = (reuse ? vaultHost?.port : profile.port) || 22
    const user = (reuse ? vaultHost?.user : profile.user)?.trim() ?? ''
    const auth: AuthMethod = (reuse ? vaultHost?.auth : profile.auth) ?? { method: 'password' }
    const rawJump = reuse ? vaultHost?.jump : profile.jump
    const jump: JumpConfig | undefined = rawJump?.host
      ? {
          host: rawJump.host,
          port: rawJump.port || 22,
          user: rawJump.user,
          auth: rawJump.auth,
          ...(secrets.jumpSecret ? { secret: secrets.jumpSecret } : {}),
        }
      : undefined
    const proxyCommand = !options.isServerMode && profile.proxyCommand?.trim()
      ? profile.proxyCommand.trim()
      : undefined

    return {
      mode: 'sshTunnel',
      ...(reuse && profile.sshHostId ? { sshHostId: profile.sshHostId } : {}),
      host,
      port,
      user,
      auth,
      ...(secrets.sshSecret ? { secret: secrets.sshSecret } : {}),
      ...(secrets.sshSecondFactor ? { secondFactor: secrets.sshSecondFactor } : {}),
      ...(jump ? { jump } : {}),
      ...(proxyCommand ? { proxyCommand } : {}),
      ...(profile.localPort && !options.isServerMode ? { localPort: profile.localPort } : {}),
      ...(secrets.trustHostKey ? { trustHostKey: secrets.trustHostKey } : {}),
      ...(secrets.trustJumpHostKey ? { trustJumpHostKey: secrets.trustJumpHostKey } : {}),
    }
  }

  const defaultPort = profile.mode === 'socks5' ? 1080 : 8080
  return {
    mode: profile.mode,
    host: profile.proxyHost?.trim() ?? '',
    port: profile.proxyPort || defaultPort,
    ...(profile.proxyUsername?.trim() ? { username: profile.proxyUsername.trim() } : {}),
    ...(secrets.proxyPassword ? { password: secrets.proxyPassword } : {}),
    ...(profile.localPort && !options.isServerMode ? { localPort: profile.localPort } : {}),
  }
}
