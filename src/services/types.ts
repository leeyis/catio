/* Catio data model types — derived from ref-ui/_extract/blob10.txt (window.DATA) */

// ---- Connection / Vault ----

export type ConnKind = 'host' | 'db' | 'tunnel' | 'rdp' | 'vnc'
export type ConnStatus = 'up' | 'idle' | 'down'

export interface Group {
  id: string
  name: string
  color: string
}

export interface ConnStats {
  cpu: number
  mem: number
  up: string
}

export interface Connection {
  id: string
  group: string
  kind: ConnKind
  name: string
  sub: string
  icon: string
  status: ConnStatus
  /** Web multi-user: the owning user's name, set only when an ADMIN is viewing someone else's
   *  connection (so the sidebar can badge "owned by X"). Absent for one's own connections. */
  ownerName?: string
  tags?: string[]
  /** User-maintained non-secret notes shown in connection details. */
  notes?: string
  lastUsed?: string
  proto?: 'ssh' | 'telnet' | 'local' | 'serial' | 'mosh' | 'vnc'
  os?: string
  /** Telnet/Mosh target host (proto === 'telnet' | 'mosh'). */
  host?: string
  /** Telnet/Mosh target port. */
  port?: number
  /** Mosh login user (proto === 'mosh'). */
  user?: string
  /** Serial device name, e.g. "COM3" / "/dev/ttyUSB0" (proto === 'serial'). */
  serialPort?: string
  /** Serial baud rate (proto === 'serial'). */
  baud?: number
  /** Protocol family (DbType) — drives DDL dialect / quoting. Keep this the
   *  family (e.g. "mysql"), not a catalog variant id, so dialect selection stays
   *  correct for MySQL-wire engines (TiDB, GoldenDB, …). */
  engine?: string
  /** Engine-catalog id (e.g. "cockroachdb") — drives branding and editor syntax, not protocol dispatch.
   *  Falls back to `engine` when absent. */
  engineId?: string
  tunnel?: string
  stats?: ConnStats
  /** 自动扫描导入的草稿连接（识别到但未验证凭证）——侧栏标「需要认证」。 */
  needsAuth?: boolean
  /** 生产环境标记（展示细描边 PROD 徽标，零左侧竖条）。 */
  prod?: boolean
  /** 默认只读保护开关（Explorer 展示中性描边只读/解锁条）。 */
  readOnly?: boolean
  /** 生产画布半透明水印开关。 */
  watermark?: boolean
  /** 是否允许保存密码（false 时每次连接与解锁必询密码）。 */
  savePassword?: boolean
  /** 连接级可见数据库/Schema 白名单正则。 */
  visibleDatabasePatterns?: string[]
}

// ---- Engine / OS metadata ----

export interface EngineMeta {
  label: string
  short: string
  color: string
}

export interface OsMeta {
  label: string
  color: string
}

// ---- Schema browser ----

export interface SchemaTable {
  name: string
  rows: string
  cols: number
  pinned?: boolean
}

export interface SchemaView {
  name: string
}

export interface SchemaFunction {
  name: string
}

export interface ExtendedObjectItem {
  name: string
  schema?: string
  detail?: string
  comment?: string
}

export interface ExtendedObjects {
  materializedViews: ExtendedObjectItem[]
  sequences: ExtendedObjectItem[]
  customTypes: ExtendedObjectItem[]
  extensions: ExtendedObjectItem[]
  rules: ExtendedObjectItem[]
  events: ExtendedObjectItem[]
  synonyms: ExtendedObjectItem[]
}

export interface SchemaNamespace {
  status?: 'unloaded' | 'loading' | 'loaded' | 'error'
  error?: string
  routineError?: string
  name: string
  open?: boolean
  tables: SchemaTable[]
  views: SchemaView[]
  functions: SchemaFunction[]
  extended?: ExtendedObjects
}

export interface Schema {
  defaultNamespace?: string
  defaultNamespaceError?: string
  db: string
  schemas: SchemaNamespace[]
}

// ---- Orders columns and rows ----

export interface TableCol {
  name: string
  type: string
  pk?: boolean
  fk?: boolean
  icon: string
}

// ---- 查询结果（通用行）----
export interface ResultColumn {
  name: string
  type: string
  pk?: boolean
  fk?: boolean
  /** Whether the column accepts SQL NULL (populated from tableStructure on live previews). */
  nullable?: boolean
  /** Optional explicit enum values for dropdown editing. */
  enumValues?: string[]
  /** Explicit icon name; overrides type-derived icon in DataGrid. Set from mock data; absent for real DB columns. */
  icon?: string
  /** Column comment, filled only for table-preview results; absent for arbitrary SQL results. */
  comment?: string
}
export type BinaryCell = [row: number, column: number]
export interface LargeValueRef {
  handleId: string
  byteLength: number
  mimeHint: string
  isBinary: boolean
}
export interface LargeValueCell extends LargeValueRef {
  row: number
  column: number
}
export interface ResultSetPage {
  label?: string
  columns: ResultColumn[]
  rows: unknown[][]
  binaryCells?: BinaryCell[]
  largeValues?: LargeValueCell[]
  rowsAffected?: number
  truncated?: boolean
}
export interface ServerMessage {
  severity: 'info' | 'notice' | 'warning' | 'error' | string
  message: string
  code?: string
  timestampMs?: number
}
export interface QueryTiming {
  totalMs: number
  connectMs?: number
  parseMs?: number
  executeMs?: number
  fetchMs?: number
}
export interface ErrorPosition {
  line: number
  column: number
  offset: number
}
export interface QueryResult {
  /** Actual storage metadata; undefined means a legacy/untyped result. */
  binaryCells?: BinaryCell[]
  /** Externalized large values (> 64 KiB) populated at UI display RPC exits only. */
  largeValues?: LargeValueCell[]
  columns: ResultColumn[]
  rows: unknown[][]
  rowsAffected?: number
  truncated?: boolean
  /** Multi-result sets from a single statement or stored procedure (WU-07). */
  resultSets?: ResultSetPage[]
  /** Server-emitted NOTICE / PRINT / WARNING messages (WU-07). */
  messages?: ServerMessage[]
  /** Execution phase timing breakdown (WU-07). */
  timing?: QueryTiming
  /** Optional server-reported SQL error line/column/offset (WU-07). */
  errorPosition?: ErrorPosition
}

export interface OrderRow {
  id: number
  customer_id: number
  _customer: string
  status: string
  total_cents: number
  currency: string
  items: number
  channel: string
  created_at: string
  updated_at: string
}

// ---- Table structures (DBX Structure tab) ----

export interface StructColumn {
  name: string
  type: string
  nullable: boolean
  default: string | null
  key: 'PK' | 'FK' | 'UNI' | ''
  extra: string
  comment: string
}

export interface StructIndexColumn {
  name: string
  order?: string | null
  nullable?: boolean | null
  expression?: string | null
}

export interface StructIndex {
  name: string
  cols: string
  unique: boolean
  method: string
  columnDefs?: StructIndexColumn[]
  predicate?: string | null
}

export interface StructConstraint {
  name: string
  kind: string
  expression: string
  columns?: string[]
  enforced?: boolean | null
}

export interface StructPartition {
  name: string
  strategy?: string | null
  expression: string
  rowsEstimate?: number | null
  sizeBytes?: number | null
}

export interface StructTableOptions {
  engine?: string | null
  charset?: string | null
  collation?: string | null
  tablespace?: string | null
  autoIncrement?: string | null
  partitionBy?: string | null
  storageParameters?: string[]
}

export interface NativeDdlResult {
  source: 'native' | 'reconstructed' | string
  ddl: string
  warnings: string[]
  engineDetail?: string | null
}

export interface ObjectDependency {
  direction: 'depends_on' | 'referenced_by' | string
  schema: string
  name: string
  objectType: string
  detail?: string | null
}

export interface TableStats {
  schema: string
  table: string
  rowCountEstimate?: number | null
  tableSizeBytes?: number | null
  indexSizeBytes?: number | null
  totalSizeBytes?: number | null
  engine?: string | null
  comment?: string | null
  extra?: [string, string][]
}

export interface StructFk {
  col: string
  ref: string
  onDelete: string
  onUpdate: string
  /** Constraint name — drives the「删除外键」entry. Absent on engines with no named
   *  FK constraint (SQLite/rqlite/DuckDB), in which case no delete entry is shown. */
  name?: string
}

export interface StructTrigger {
  name: string
  /** BEFORE | AFTER | INSTEAD OF (display only; absent on engines that don't report it). */
  timing?: string
  /** INSERT | UPDATE | DELETE (display only; may be a combined string). */
  event?: string
}

export interface TableStructure {
  comment: string
  columns: StructColumn[]
  indexes: StructIndex[]
  fks: StructFk[]
  /** Trigger list. Optional so older fixtures/callers that predate D1 still type-check;
   *  the live `tableStructure` service always populates it (empty for engines w/o triggers). */
  triggers?: StructTrigger[]
  constraints?: StructConstraint[]
  partitions?: StructPartition[]
  options?: StructTableOptions | null
}

// ---- ER model ----

export interface ErTable {
  name: string
  x: number
  y: number
}

export interface ErRelation {
  from: string
  fromCol: string
  to: string
  toCol: string
  fromSchema?: string
  toSchema?: string
  /** Provider grouping identity, not necessarily an ALTER TABLE constraint name. */
  constraintId?: string
  ordinal?: number
  columnCount?: number
}

export interface ErModel {
  tables: ErTable[]
  relations: ErRelation[]
}

// ---- Recent sessions ----

export interface Recent {
  id: string
  kind: ConnKind
  ref: string
  title: string
  detail: string
  when: string
  icon: string
  accent: string
}

// ---- AI agent threads ----

export interface AgentStep {
  kind: 'sql' | 'shell'
  target: string
  label: string
  code: string
  result: string
  tone: string
}

export interface AgentSnippet {
  kind: 'sql' | 'shell'
  action: string
  target: string
  code: string
  result: string
}

/** Covers both aiThread messages (steps + text2) and aiSql/aiShell messages (snippet + text2) */
export interface ChatMessage {
  role: 'user' | 'agent'
  text: string
  /** Multi-step execution blocks (aiThread agent messages) */
  steps?: AgentStep[]
  /** Follow-up text after steps or snippet */
  text2?: string
  /** Single generated/optimised snippet (aiSql / aiShell agent messages) */
  snippet?: AgentSnippet
}

// ---- AI quick actions ----

export interface QuickAction {
  icon: string
  label: string
}

export interface AiQuickActions {
  sql: QuickAction[]
  shell: QuickAction[]
}

// ---- Snippets ----

export interface Snippet {
  id: string
  scope: string
  desc: string
  icon: string
  code: string
}

// ---- SFTP ----

export interface SftpItem {
  name: string
  /** Absolute remote path of this entry. */
  path: string
  type: 'dir' | 'file' | 'link'
  /** Size in bytes (0 for directories). */
  size: number
  /** Modified time, unix epoch seconds (0 if unknown). */
  modified: number
  /** Permission string, e.g. "drwxr-xr-x". */
  permissions: string
  owner: string
  group: string
}

export interface Sftp {
  path: string
  items: SftpItem[]
}

/** Progress payload for a `transfer-progress-{id}` event. */
export interface TransferProgress {
  id: string
  filename: string
  bytesTransferred: number
  totalBytes: number
  percent: number
}

// ---- Terminal buffer ----

export interface TermLine {
  t: 'sys' | 'prompt' | 'out' | 'err'
  s?: string
  host?: string
  path?: string
  cmd?: string
  cursor?: boolean
}

// ---- Tunnels ----

export interface Tunnel {
  id: string
  type: 'L' | 'R' | 'D'
  label: string
  via: string
  local: string
  remote: string
  status: ConnStatus
  bytes: string
  engine?: string
}

// ---- Jump chain ----

export type JumpNodeKind = 'local' | 'jump' | 'target'

export interface JumpNode {
  name: string
  kind: JumpNodeKind
  detail?: string
}

// ---- Monitoring ----

export interface Gpu {
  idx: number
  name: string
  util: number[]
  utilNow: number
  memUsed: number
  memTotal: number
  temp: number
  power: number
  powerCap: number
  fan: number
  procs: string
  driver: string
}

export interface Proc {
  pid: number
  cmd: string
  cpu: number
  mem: number
}

export interface MonitorSystemInfo {
  os: string
  kernel: string
  uptimeSeconds: number
  processCount: number
}

export interface MonitorCpuInfo {
  model: string
  sockets: number
  physicalCores: number
  threads: number
  frequencyMhz: number | null
  l3Cache: string
  temperatureC: number | null
  load1: number
  load5: number
  load15: number
  userPct: number
  systemPct: number
  iowaitPct: number
}

export interface MonitorMemoryInfo {
  total: string
  used: string
  available: string
  cache: string
  swapTotal: string
  swapUsed: string
  active?: string
  inactive?: string
  slab?: string
  dirty?: string
  writeback?: string
  pressureSomePct?: number | null
  pressureFullPct?: number | null
}

export interface MonitorNetworkInfo {
  interface: string
  interfaceCount: number
  rxMbps: number
  txMbps: number
  linkSpeedMbps: number | null
  duplex: string
  ipv4: string
  packetsPerSecond: number
  tcpConnections: number
  drops: number
  errors: number
}

export interface MonitorDiskUsage {
  device: string
  fsType: string
  mount: string
  total: string
  used: string
  available: string
  usedPct: number
  inodePct: number | null
}

export interface MonitorDiskIo {
  readMbps: number
  writeMbps: number
}

export interface Monitor {
  host: string
  cpu: number[]
  mem: number[]
  net: number[]
  netRx: number[]
  netTx: number[]
  disk: number
  /** Total / used root-filesystem size, human-readable (e.g. "500 GB"). */
  diskTotal: string
  diskUsed: string
  cores: number
  memTotal: string
  memUsed: string
  gpus: Gpu[]
  procs: Proc[]
  system: MonitorSystemInfo
  cpuInfo: MonitorCpuInfo
  memoryInfo: MonitorMemoryInfo
  networkInfo: MonitorNetworkInfo
  disks: MonitorDiskUsage[]
  diskIo: MonitorDiskIo
}

// ---- Multi-Exec ----

export type MultiExecState = 'done' | 'running' | 'queued' | 'error'

export interface MultiExecTarget {
  id: string
  name: string
  state: MultiExecState
  out: string
}

export interface MultiExec {
  cmd: string
  targets: MultiExecTarget[]
}

// ---- History ----

export interface HistoryItem {
  id: string
  kind: 'sql' | 'shell'
  target: string
  text: string
  when: string
  dur: string
  exitCode?: number
  /** Absolute epoch seconds — used to interleave SSH + DB history into one timeline. */
  ts?: number
  /** Database engine/dbType recorded at query time (DB rows only). Drives the
   *  history panel's "filter to the active tab's database type". */
  engine?: string
  /** Friendly connection name recorded at write time, so closed connections show
   *  a readable label rather than the internal connId. */
  name?: string
  /** Stable saved-profile id — lets history be deleted alongside its connection. */
  profileId?: string
  /** Whether execution succeeded (defaults to true for legacy rows). */
  success?: boolean
  /** Affected rows for DML / import / transfer operations. */
  affectedRows?: number
  /** Sanitized error message when success === false. */
  error?: string
  /** Activity category: query | data_change | schema_change | import | transfer. */
  activityKind?: 'query' | 'data_change' | 'schema_change' | 'import' | 'transfer'
  /** Optional compensating rollback SQL (executed strictly via useWriteGuard). */
  rollbackSql?: string
}

// ---- Automation ----

export interface Automation {
  id: string
  name: string
  kind: 'ansible' | 'opentofu'
  desc: string
  hosts: number
}

// ---- Tabs ----

export interface Tab {
  id: string
  kind: 'terminal' | 'sql' | 'remote-file'
  connId: string
  title: string
  /** Live SSH session id (ORCH). Omitted for demo/mock tabs. */
  sessionId?: string
  /** Remote file path (kind === 'remote-file'). */
  path?: string
  /** Unsaved-changes indicator for remote-file tabs (drives the tab bar dot). */
  dirty?: boolean
}

// ---- Top-level DATA shape ----

export interface CatioData {
  groups: Group[]
  connections: Connection[]
  engineMeta: Record<string, EngineMeta>
  osMeta: Record<string, OsMeta>
  schema: Schema
  ordersColumns: TableCol[]
  ordersRows: OrderRow[]
  statusTones: Record<string, string>
  sampleSQL: string
  recent: Recent[]
  aiThread: ChatMessage[]
  aiSql: ChatMessage[]
  aiShell: ChatMessage[]
  aiQuickActions: AiQuickActions
  snippets: Snippet[]
  termLines: TermLine[]
  tunnels: Tunnel[]
  jumpChain: JumpNode[]
  monitor: Monitor
  multiExec: MultiExec
  history: HistoryItem[]
  automation: Automation[]
  tableStructures: Record<string, TableStructure>
  erModel: ErModel
  byId: Record<string, Connection>
}
