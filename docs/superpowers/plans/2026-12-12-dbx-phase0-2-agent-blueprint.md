# Agent 执行蓝图：Catio ↔ DBX（v0.6.79+）Phase 0–2 融合实施规格

> **目标读者**：执行编码、测试、重构与验收的 **AI Agent**（非人类排期文档，不含人日/人周估算）。
>
> **上游与代码基线**：
> - Catio 基线：`main@96b7fbd`（后续文档基线 `e6b3cbf`）
> - DBX 参考基线：`https://github.com/t8y2/dbx` `main@8ba21ed6`（`v0.6.79+`）
> - 关联全景 GAP 文档：[docs/catio-vs-dbx-gap-2026-12-12.md](../../catio-vs-dbx-gap-2026-12-12.md)
> - 关联高保真交互原型（UI 融合契约）：[docs/prototypes/dbx-parity-phase0-2.html](../../prototypes/dbx-parity-phase0-2.html)
> - 关联动作归属契约：[docs/design/database-workspace-v0/ACTION-MAP.md](../../design/database-workspace-v0/ACTION-MAP.md)

---

## 0. 全局硬约束（所有 Work Unit 强制遵守，违反即验收失败）

1. **Scope 冻结（Non-Goals）**：
   - **禁止**实现中间件/配置中心（Kafka / RocketMQ / RabbitMQ / Pulsar / MQTT / Nacos / Consul / ZooKeeper / etcd）。
   - **禁止**实现第三方沙箱插件市场与 SDK。
   - 本蓝图严格限定在 **Phase 0–2（Wave 0 → Wave 2，共 15 个原子 Work Unit：`WU-01`–`WU-15`）**；Phase 3–5 能力不在本批次触碰。
2. **宿主架构与 UI 融合纪律**：
   - 必须融合进 Catio 现有外壳（`TitleBar`、`Sidebar`、`WorkbenchTabs`、`DbWorkbench`、`SchemaBrowser`、`TablePane`、`SqlConsole`、`IconRail`），**不得**破坏 SSH / SFTP / VNC / RDP / MCP / Agent / Scan / Server 多用户隔离。**严禁**修改 `IconRail` 既有 10+1 图标顺序或将数据库局部开关塞入应用级 `IconRail` / 全局设置齿轮。
   - 严格遵守 `ACTION-MAP.md`：**每个动作只有一个常驻主入口**；对象工作区保持单行页签（`数据 | 列 | 索引 | 外键 | 约束 | 触发器 | 分区 | DDL`），不得再次嵌套“结构”二级标签；严格沿用现有 `DataGrid.tsx` 两行式工具栏（行 1：表名胶囊 + 单色线性图标操作；行 2：`WHERE` / `ORDER BY` / `应用`）与底栏状态栏（含 `[已截断]`、多格选中时条件出现的 9 项统计汇总、右下角三色变更计数指示点与 `50/100/500` 分页）。
   - **全局入口唯一裁决（四方交叉评审定稿）**：
     - 命令面板与全局速开统一升级现有 `DatabaseCommandPalette.tsx`：**唯一常驻 UI 入口保留在 Explorer 顶栏 `⌘` 按钮**，全局双绑 `Ctrl/⌘+K` 与 `Ctrl/⌘+Shift+P`（不在 TitleBar 重复放搜索框）。
     - 全局数据作业中心（`DataJobsPopover`）：**条件显隐于 TitleBar 主题切换按钮左侧**（仅当存在运行中或近期数据作业时显现单图标 + 描边隔离圆点，空闲时保持原有纯净双图标）。
     - Schema Diff / Data Compare / 跨库迁移 / 全库搜数据 / 整库导出 / ER 图的自然主入口全部归属 `SchemaBrowser` 的 Schema/表 `...` 与右键菜单（移除表对象头违规的快捷按钮）。
     - 同步修复 `src/components/Icon.tsx` 缺失 `pin` 路径导致预览固定按钮回退为圆圈的既有缺陷（预览用 `pin`，未保存脏态用实心琥珀圆点）。
   - **极度克制的视觉纪律**：禁止一切纵向彩色装饰条（Vault 连接行、单元格脏标记、Toast 等均禁止左侧竖条）；全彩品牌图标仅限 Vault 与对象树连接头的 `public/logos/db/*.svg`（暗色下瓷砖柔化为 `#EFE9DF`/`#E3EFE7` 防反光）；主区保持 92%+ 单色灰阶与统一 `stroke-linecap/linejoin="round"` 线性图标；DataGrid 正文单色、禁用多色状态药丸，`PK` 沿用暖琥珀色，仅在 PROD 只读锁/细描边标、危险确认与 Diff 增删行克制使用语义色；图表视图仅用单主色阶梯透明；所有可见文案极简直接，禁止解释性废话。
   - 所有新增 UI 仅使用 `src/styles/tokens.css` CSS 变量，必须通过 **Dawn / Amber / Grove 三主题**核验，同步更新 `src/i18n/zh.json` 与 `src/i18n/en.json`。
   - **Phase 0–2 范围护栏（明确下沉至 Phase 3/4，防止 WU 膨胀）**：Leaflet GIS 地图预览、HTTP 脚本隧道、Parquet 导入、导入列值生成器、MySQL `LOAD DATA`、Transfer 覆盖前自动备份表（Phase 2 用重输精准表名确认兜底）、多窗口拆窗 (`DetachedTab`)、`.dbx-result` 离线归档、代码/网格美化截图、VSCode 片段导入与文档书签均明确推迟至 Phase 3/4。
3. **双端三层同步注册规则**：
   - 每个新增后端命令必须同时接入：
     1. `src-tauri/src/db/commands.rs`（`#[tauri::command]` 实现，全部 DTO 使用 `#[serde(rename_all = "camelCase")]`）
     2. `src-tauri/src/lib.rs`（`invoke_handler!` 注册）
     3. `src-tauri/src/server.rs`（`POST /api/invoke` 路由分发 + 所属用户连接权限校验；涉及桌面本机路径的命令在 Web 模式必须走受控字节流/临时会话句柄，严禁暴露服务端任意路径）
     4. `src/services/db*.ts`（`rpc()` 类型化封装 + 非 Tauri/Server 的显式错误或兼容回退）
4. **安全与生命周期不变量**：
   - **零 Secret 落盘**：数据库密码、SSH 密码/passphrase、代理密码、Client Key 内容、临时解锁 token 不得写入 `DbProfile` / `localStorage` / 任务配置 / 诊断日志 / `Debug` 输出。
   - **资源必清理**：所有 SSH 隧道、查询会话、大值句柄、流式导出/导入任务句柄必须绑定 `connId` 与 `operationId`，并在 `disconnect` / `cancel` / `Drop` 时确定性释放。
   - **禁止裸 `cargo test`**：Rust 后端验证使用 `cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib` 及显式 `--test <target>`；前端使用 `npx vitest run <target>`、`npx tsc --noEmit`、`npm run build`。
   - **单逻辑单元单 Commit**：每完成一个 `WU-xx` 并通过其验收门禁后，仅暂存本次改动文件并提交（语义化英文前缀 + 中文 subject）。

---

## 1. 依赖 DAG 与并行拓扑（Wave 编排）

```mermaid
flowchart TD
  WU01["WU-01\nDB-over-SSH 与多层传输层"]
  WU02["WU-02\n只读保护/限时解锁/mTLS/探活"]
  WU03["WU-03\n声明式能力清单与 db/sql 模块"]

  WU04["WU-04\nDataGrid 虚拟滚动与大值分块"]
  WU05["WU-05\nDataGrid 单元格回滚/虚拟行/粘贴/提取器"]
  WU06["WU-06\nDataGrid Filter/Sort构造器/FK跳转/Hex-JSON查看器"]
  WU07["WU-07\nSQL 编辑器 Web Worker/Gutter/参数/Hover/多结果/多库"]
  WU08["WU-08\nSQL 文件库/工作区持久化/⌘K/全库搜/6工具导入"]

  WU09["WU-09\n原生真实 DDL 与扩展对象元数据/管理"]
  WU10["WU-10\n多变更表结构设计器与 SQLite 安全重建"]
  WU11["WU-11\nSchema Diff 结构对比与依赖拓扑部署"]
  WU12["WU-12\n批量多表流式 Data Compare"]
  WU13["WU-13\n统一任务中心与流式后端导出"]
  WU14["WU-14\n多编码/Excel工作表流式导入与 SQL 文件增强"]
  WU15["WU-15\n多对象结构+数据跨库迁移与作业树"]

  WU01 --> WU02
  WU03 --> WU04
  WU03 --> WU07
  WU03 --> WU09
  WU02 --> WU05
  WU02 --> WU07
  WU02 --> WU10
  WU02 --> WU11
  WU02 --> WU12
  WU02 --> WU13
  WU02 --> WU14
  WU02 --> WU15

  WU04 --> WU05
  WU04 --> WU06
  WU07 --> WU08

  WU09 --> WU10
  WU09 --> WU11
  WU09 --> WU13
  WU09 --> WU15
  WU13 --> WU14
  WU13 --> WU15
```

- **Wave 0（基座）**：`WU-01`、`WU-03` 可并行；`WU-02` 紧接 `WU-01` 后完成。
- **Wave 1（高频核心体验）**：`WU-04` 与 `WU-07` 可并行；`WU-05`、`WU-06` 依赖 `WU-04`；`WU-08` 依赖 `WU-07`。
- **Wave 2（结构、对比与数据管道）**：`WU-09` 为前置核心；完成后 `WU-10`、`WU-11`、`WU-12`、`WU-13` 四路高度并行；`WU-14`、`WU-15` 依赖 `WU-13`（及 `WU-09`）。

---

## 2. Wave 0（Phase 0）：传输层、安全护栏与架构底座

### `WU-01`：DB-over-SSH 隧道与多层传输通道贯通
- **Depends On**：无
- **UI 融合锚点**：修复 `src/components/modals/NewConnectionModal.tsx`（第 565–630 行、第 1104–1232 行）中未接通的 DB SSH 隧道空壳（删除硬编码 `10.0.4.2:5432`）；在连接详情/编辑处呈现实时路由拓扑；参考原型 `modal-conn` → `transport` 页签。
- **Target Files**：
  - Create: `src-tauri/src/db/transport.rs`, `src/state/dbTunnelProfiles.ts`
  - Modify: `src-tauri/src/ssh/tunnel.rs`（抽出 `open_local_forward_on_handle`）, `src-tauri/src/ssh/import.rs`（扩展 `ProxyCommand` 解析）, `src-tauri/src/db/driver.rs`, `src-tauri/src/db/mod.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`（含 `dbConnectArgsFromProfile`）, `src/state/dbConnections.ts`, `src/components/modals/NewConnectionModal.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `ConnectArgs` 新增 `#[serde(default)] pub transport: Option<DbTransportConfig>`（支持：`SshTunnel { host, port, user, auth_method, key_path, secret_in_memory, jump: Option<JumpSpec>, proxy_command: Option<String>, allow_exec_channel_proxy: bool, local_port: Option<u16>, trust_host_key: Option<String> }`、`Proxy { kind: Socks5 | Http, host, port, user, secret_in_memory }`、`SharedProfileRef { profile_id }`；`Debug` 必须隐藏全部 secret）。
  - **SSH 复用与安全纠偏（禁止调用跳校验的 `connect_authenticated`）**：`src-tauri/src/db/transport.rs` 必须调用 `crate::ssh::conn::connect_checked(args, known_hosts_dir)` 保留 TOFU 主机指纹校验（未知/变更返回 `HostKeyUnknown/Mismatch` 由前端确认），并在 `ssh/tunnel.rs` 抽出接收 `Arc<Mutex<Handle<ClientHandler>>>` 的 `open_local_forward_on_handle` 绑定 `127.0.0.1:<local_port|0>`；`ManagedTransport` 同时持有目标 `Handle` 与 `Option<Handle>` 跳板句柄（`Drop` 时 abort 监听 task 并释放双句柄）。
  - `ManagedDriver` 包装任意 `Arc<dyn Driver>` 与 `Option<Arc<ManagedTransport>>`：`connect()` 重写目标 `host = 127.0.0.1, port = local_port`；`fork_query_session()` 复用同一 `ManagedTransport` 引用计数；`db_test_connection` 结束时立即 drop 临时隧道。
  - 新增命令：`db_test_transport(transport: DbTransportConfig, target_host: String, target_port: u16) -> Result<TransportTestResult, DbError>`。
- **DBX Reference**：`crates/dbx-types/src/models/connection.rs`（`TransportLayerConfig`）、`crates/dbx-drivers/src/db/{ssh_tunnel,proxy_tunnel,transport_layer_tunnel}.rs`。
- **Hard Invariants**：
  - 复用 Catio 已保存 SSH 主机（`sshHostId`）时，仅在连接瞬间于前端组装内存态 `SshTunnel` 凭据并传给后端；`DbProfile` 只保存 `sshHostId` / 非敏感代理 host/port；同步扩展 `dbConnectArgsFromProfile` 确保侧栏/首页重连不丢 `transport`。
  - JDBC sidecar 连接也走 `127.0.0.1:<local_port>`，透明支持 Oracle/达梦/DB2 走 SSH 隧道；严禁默认跳过 `known_hosts` 指纹校验。
- **Verification Gate**：
  - Rust 单测：隧道生命周期 Drop 释放端口与跳板双句柄、TOFU 指纹未信任拦截、凭据 Debug 脱敏、无效代理地址 fail-closed。
  - 集成测试：利用本仓已有 SSH 测试夹具或本地 sshd 验证 `db_test_connection` + `db_connect` + `fork_query_session` + `db_disconnect` 后无遗留监听端口。
  - 前端：`npx vitest run src/components/modals/NewConnectionModal.test.tsx` + `npx tsc --noEmit`。

### `WU-02`：只读保护、临时限时写入解锁、mTLS、生产水印与连接探活
- **Depends On**：`WU-01`
- **UI 融合锚点**：`NewConnectionModal.tsx` 增加 `SSL / TLS` 与 `安全与超时` 页签（原型 `modal-conn`）+ `URI 粘贴解析` + **通用自定义 JDBC** 入口 + `不保存密码` / `可见库白名单正则`；`SchemaBrowser.tsx` 顶部嵌入克制的中性描边只读/限时解锁条（原型 `#ro-strip` + `#modal-unlock`，拦截时保留挂起操作意图与审计 `reason`）；`DbWorkbench.tsx` 画布层叠可切换半透明生产水印（原型 `#prod-watermark`，开关归属连接安全设置而非 IconRail）；Vault 卡片仅显示克制的细描边 `PROD` 徽标（**禁止左侧竖条**）。
- **Target Files**：
  - Create: `src-tauri/src/db/safety.rs`, `src/components/dbviews/WriteUnlockModal.tsx`, `src/services/connectionUri.ts`
  - Modify: `src-tauri/src/db/driver.rs`, `src-tauri/src/db/manager.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/db/drivers/{postgres,mysql,sqlserver,mongo,redis,http,jdbc,jdbc_config}.rs`, `src-tauri/src/mcp/core.rs`, `src-tauri/src/server.rs`, `src-tauri/src/server_sql_file.rs`, `src-tauri/src/lib.rs`, `src/services/db.ts`（含 `dbConnectArgsFromProfile`）, `src/services/dbEngines.ts`, `src/state/{dbConnections,schemaFilter}.ts`, `src/components/workbench/{DbWorkbench,SchemaBrowser}.tsx`, `src/components/modals/NewConnectionModal.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `ConnectArgs` 新增：`client_cert_path`, `client_key_path`, `read_only: bool`, `is_production: bool`, `production_databases: Vec<String>`, `save_password: bool`, `connect_timeout_secs`, `query_timeout_secs`, `write_timeout_secs`, `manual_transaction_timeout_secs`（默认 300s 自动回滚防长锁）, `idle_disconnect_secs`, `keepalive_interval_secs`, `init_script: Option<String>`, `visible_database_patterns: Vec<String>`, `custom_jdbc_url: Option<String>`, `custom_jdbc_class: Option<String>`, `custom_jdbc_jars: Vec<String>`。
  - **全路径后端只读门禁（下沉至 `ConnManager` 统一强制拦截）**：`safety::assert_write_allowed(conn_id, target_db, sql_or_op)` 必须覆盖**全部写路径**：
    1. `commands.rs` 全部写命令（`db_query`/`db_query_page` 写分类语句、`db_query_session_transaction` 提交、`db_apply_edits`、`db_exec_batch`、`db_drop_object`、`db_drop_table_child_object`、`db_rename_object`、`db_truncate_table`、`db_duplicate_table_structure`、`db_save_object_source`、`db_import_table*`、`db_transfer_table`、`db_run_sql_file*`、`db_redis_edit`）；
    2. **MCP 写入工具**：`src-tauri/src/mcp/core.rs` 的 `tool_write_sql` 与 `tool_insert_rows`；
    3. **Web Server 独立写路由**：`src-tauri/src/server.rs` 的 `db_import_table_bytes`、`db_query_session_transaction` 与 `src-tauri/src/server_sql_file.rs` 的 `db_run_sql_file_bytes`。
  - 新增命令：`db_unlock_writes(conn_id, duration_secs, reason)`、`db_lock_writes(conn_id)`、`db_write_unlock_state(conn_id)`、`db_connection_parameters(conn_id)`（查看服务端运行参数）、`db_change_expired_password(args, new_password)`、`db_test_connection_info(args)`（返回版本/字符集/排序规则/大小写规则）；推送事件 `db://connection-liveness`（`{ connId, state: 'lost' | 'idle_closed', atMs }`）。
  - 复用 `src/state/schemaFilter.ts` 扩展可见库/Schema 白名单正则过滤与系统 Schema 显隐。
- **DBX Reference**：`crates/dbx-core/src/safety/{production_safety,write_unlock}.rs`、`crates/dbx-core/src/query/read_only_gate.rs`、`apps/desktop/src/components/connection/{ReadOnlySessionControl,ConnectionWatermarkSettings,ConnectionParametersDialog,ExpiredPasswordDialog}.vue`。
- **Hard Invariants**：
  - `read_only = true` 时的写拦截必须在 Rust 后端生效（含 MCP 与 Web Server 路由）；仅在内存中存在有效且未过期的 `WriteUnlockGrant` 时放行，到期自动失效。
  - `save_password = false` 时密码不写入 Keychain 与 Profile，每次建连弹窗输入；`write_timeout_secs` 超时仅停止客户端等待并返回“未知终态，请核验目标”，**不得**宣称已回滚或自动重放。
- **Verification Gate**：
  - Rust 单测：覆盖全部 `commands.rs` 写入口 + `mcp/core.rs`（`tool_write_sql` / `tool_insert_rows`）+ Web `db_import_table_bytes` / `db_run_sql_file_bytes` 在 `read_only=true` 下均返回 `DbError::ReadOnlyBlocked`；解锁倒计时到期自动重新拦截；mTLS（含 `sqlserver.rs`）与 URI 解析单测；自定义 JDBC 连接 H2 实测。

### `WU-03`：声明式引擎能力清单与独立 `db/sql` 纯函数模块
- **Depends On**：无
- **UI 融合锚点**：无直接视觉变更；前端 `DbCapabilities` 类型与门控全面由后端单一真相清单驱动，消除前后端硬编码引擎名分支（如 `TablePane.tsx`、`StructureView.tsx`、`DbWorkbench.tsx` 中散落的 `['mongodb','elasticsearch','redis']` 判定）；顺带在 `src/components/Icon.tsx` 补齐标准 `pin` 路径（修复预览固定图标回退为圆圈的既有缺陷）。
- **Target Files**：
  - Create: `src-tauri/src/db/sql/mod.rs`, `src-tauri/src/db/sql/{dialect_profile,identifiers,risk,splitter,types}.rs`
  - Modify: `src-tauri/src/db/capabilities.rs`, `src-tauri/src/db/dialect.rs`, `src-tauri/src/db/sql_file.rs`, `src-tauri/src/db/mod.rs`, `src/services/db.ts`, `src/components/Icon.tsx`
- **Rust / TS 契约**：
  - `Capabilities` 扩展字段：`native_ddl`, `table_designer`, `sqlite_rebuild`, `constraints`, `partitions`, `sequences`, `materialized_views`, `triggers`, `schema_diff`, `data_compare`, `structure_transfer`, `explain_plan`, `streaming_export`, `large_value_chunks`, `row_identity`。
  - **复用抽离**：从 `src-tauri/src/db/sql_file.rs`（L40–270 已有流式跨块 PG `$$`/`$tag$` 与 MySQL `DELIMITER` 切分）抽离 `SqlStatementSplitter` 到 `db/sql/splitter.rs`，增量补齐 **Oracle `q'[...]'` 跨块切分**与 **SQL Server `GO`**。
  - `db/sql/risk.rs` 统一提供只读/安全写/高危写/DDL 分类（含可写 CTE 识别），供 `WU-02` 只读门禁与多库执行门禁共用。
- **DBX Reference**：`crates/dbx-types/src/database_manifest.rs`、`crates/dbx-sql-core/src/{sql,sql_risk}.rs`、`crates/dbx-sql-dialect/src/sql_dialect/`.
- **Verification Gate**：
  - Rust 纯函数单测覆盖上述全部词法/方言边界（含跨 chunk Oracle q-quote）与 11 个协议族能力快照断言；`cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib` 全绿。

---

## 3. Wave 1（Phase 1）：高频核心体验（DataGrid / SQL 编辑器 / SQL 文件库 / 工作区）

### `WU-04`：DataGrid 双向虚拟滚动与大字段流式分块读写
- **Depends On**：`WU-03`
- **UI 融合锚点**：`src/components/dbviews/DataGrid.tsx` 表格主体无感替换为虚拟化滚动容器（支持分页 + 无限滚动切换）；超阈值大字段单元格渲染 `BIN · 42.8 KB` / `TEXT · 1.2 MB` 胶囊，点击在右侧抽屉分块查看或下载（原型 `#main-dgrid`）。
- **Target Files**：
  - Create: `src-tauri/src/db/large_value.rs`, `src/components/dbviews/gridVirtualizer.ts`
  - Modify: `src-tauri/src/db/result.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/dbviews/DataGrid.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 查询结果对超过 `64 KiB` 的单单元格值返回截断预览 + `LargeValueRef { handleId, byteLength, mimeHint, isBinary }`（按 `connId` + 租约 TTL 托管并设总内存上限）。
  - 新增命令：`db_read_large_value_chunk(conn_id, handle_id, offset, length)`、`db_download_large_value(conn_id, handle_id, path)`（Web 模式走 HTTP 流式下载）、`db_release_large_value(conn_id, handle_id)`。
- **DBX Reference**：`src-tauri/src/commands/query.rs`（`read_large_value_chunk`/`download_large_value`）、`apps/desktop/src/lib/dataGrid/{dataGridInfiniteScroll,dataGridLargeValues}.ts`。
- **Verification Gate**：
  - 单测验证 10,000 行渲染 DOM 节点数恒定 `< 120`；大值句柄在连接断开与超时后自动释放；SQLite/PG 插入 2 MiB BLOB 真实分块读取校验 SHA-256 一致。

### `WU-05`：DataGrid 编辑深度增强（复用 `revertCell`/`copySql`/`__ctid` + 粘贴新增/条件批量更新/JOIN 回写/提取器）
- **Depends On**：`WU-02`, `WU-04`
- **UI 融合锚点**：原型 `#main-dgrid` 与 `.dg-status`：保持 `DataGrid.tsx` 真实工具栏（`+` 为插入空白行，粘贴新增行与批量编辑/查找替换收纳进右键菜单与快捷键 `⌘V`/`⌘F`）；已编辑单元格仅显示微暖底色与 4px 右上角点（hover 显示 `↺`，禁止左侧竖条）；底栏右下角保留三色变更计数圆点（绿/琥珀/红）；无主键表在底栏显示虚拟行标识切换。
- **已有复用底座（严禁重造）**：
  - `DataGrid.tsx`（L634/L734/L1438）**已有 `revertCell`**（key 格式 `${rowIdx}-${col}`），直接保留并补齐右键与 `⌘Z` 快捷键；
  - `src/components/dbviews/copySql.ts`（L50–70）**已有复制为 `UPDATE`**（含 `ctid` `keyOverride` 与 `binaryCells`），直接基于此扩展自定义提取器；
  - `TablePane.tsx`（L61–77）+ `DataGrid.tsx`（L358–390）**已有 PG `__ctid` 与 `rowKeys`/`keyColumn` 读写机制**，沿用同一契约增量扩展。
- **Target Files**：
  - Create: `src/components/dbviews/gridPasteParser.ts`, `src/components/dbviews/gridExtractors.ts`, `src/components/dbviews/DataGridExtractorModal.tsx`, `src/components/dbviews/VirtualRowIdPicker.tsx`, `src/components/dbviews/DataGridSearchBar.tsx`, `src/components/dbviews/EnumTemporalCellEditors.tsx`
  - Modify: `src-tauri/src/db/dml.rs`, `src-tauri/src/db/write_ops.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/db/drivers/{sqlite,postgres,jdbc}.rs`, `src/components/dbviews/{DataGrid,copySql}.tsx`, `src/components/workbench/TablePane.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `EditRequest` 新增 `#[serde(default)] pub original_cells: Vec<(String, Value)>`（启用并发冲突保护：`WHERE pk = ? AND col = orig`，受影响行数 `!= 1` 时拒绝提交并回滚事务）。
  - 虚拟行标识扩展：沿用现有 `rowKeys`/`keyColumn` 契约，在 PG `__ctid` 基础上补齐 SQLite `rowid`（非 `WITHOUT ROWID`）、Oracle `ROWID` 与经当前表唯一索引证实的显式键列。
  - 新增命令：`db_analyze_query_editability(conn_id, sql)`（分析单表及 JOIN 查询结果可回写列与基表映射，按基表分组提交 DML）与 `db_execute_conditional_update(conn_id, req)`（面向选中列/筛选条件的批量更新与预览，受 `WU-02` 只读门禁约束）。
  - 前端补齐网格内查找与批量替换条（`⌘F` 悬浮右上角，支持当前页/当前列/选区替换）、枚举下拉与日期时间专用单元格编辑器、剪贴板 TSV/CSV 粘贴转 `newRows` 草稿（严禁直写库）、自定义复制提取器。
- **DBX Reference**：`apps/desktop/src/components/grid/{DataGridVirtualRowIdentifier,DataGridExtractorDialog,DataGridSearchBar,DataGridBulkEditDialog,EnumCellEditor,TemporalCellEditor}.vue`、`apps/desktop/src/lib/dataGrid/{dataGridInsertPaste,dataGridCopyExtractor,dataGridReplace,joinedRowChanges}.ts`。
- **Verification Gate**：
  - Vitest 覆盖 `revertCell` 单格撤销与 `⌘Z`、多行 TSV/CSV 粘贴转草稿、查找替换、自定义提取器、并发修改受影响行数 0 回滚；真实 SQLite/PG 验证无主键表 `rowid`/`ctid` 与 JOIN 回写。

### `WU-06`：DataGrid 多格 9 项统计、Filter/Sort 双向联动、外键内联预览与扩展侧栏检查器
- **Depends On**：`WU-04`
- **UI 融合锚点**：严格沿用真实 `DataGrid.tsx` 两行式工具栏：`eye` 下拉收纳列显隐/隐藏空列/隐藏相同列/冻结首列/列查找与列布局持久化；`filter` 与 `WHERE`、`arrow-up-down`/点击列头与 `ORDER BY` 严格双向同步；多格选中时在底栏中部浮现紧凑统计芯片（`求和: 4,968.50 ▾` 展开 9 项统计并单点复制）；外键单元格点文字选中、点尾部 `↗` 弹出外键行内联预览卡片 + 跳表；复用现有右侧 `DatabaseRecordInspector` / `DatabaseValueInspector` 升级为 `记录 | 列查找 | Hex / JSON` 多页签抽屉。
- **已有复用底座（严禁重造）**：
  - `src/components/dbviews/gridSelection.ts`（已有矩形/行多选）直接挂载 9 项选区聚合统计；
  - `src/components/dbviews/gridFilter.ts`（已有 8 操作符 AND/OR 筛选）直接升级支持生成方言安全 `WHERE` 回填 `SqlClauseInput`；
  - `DatabaseRecordInspector.tsx` & `DatabaseValueInspector.tsx` 直接扩展为多页签检查器；
  - `ResultInsights.tsx`（已有 `profile / transpose / chart`）直接增强 X/Y 多列与单主色阶梯折线/柱状/饼图。
- **Target Files**：
  - Create: `src/components/dbviews/gridSelectionMetrics.ts`, `src/components/dbviews/DataGridDistinctPopover.tsx`, `src/components/dbviews/DataGridColumnFinder.tsx`, `src/components/dbviews/DataGridHexViewer.tsx`, `src/components/dbviews/DataGridJsonDiff.tsx`, `src/components/dbviews/ForeignKeyPreviewPopover.tsx`, `src/components/dbviews/columnFormatter.ts`
  - Modify: `src-tauri/src/db/dialect.rs`, `src-tauri/src/db/commands.rs`, `src/components/dbviews/{DataGrid,gridFilter,DatabaseRecordInspector,DatabaseValueInspector,ResultInsights}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增命令：`db_column_distinct_values(conn_id, schema, table, column, where_clause, limit)` 返回 `(value, count)`（上限 200 项）与 `db_fetch_fk_preview(conn_id, ref_schema, ref_table, key_pairs)`（查单条外键被引用记录供内联预览）。
  - `gridSelectionMetrics.ts` 纯函数计算 9 项指标：`sum / average / median / min / max / count / distinct / cells / rows`，支持记住默认展示指标与一键复制。
  - 列格式化器（Unix 秒/毫秒时间戳、日期模板、二进制显示）与列布局持久化（每连接+表保存列显隐/顺序/像素宽），右键菜单支持高亮重复值与 NULL。
- **DBX Reference**：`apps/desktop/src/components/grid/{DataGridPagination,DataGridFilterBuilder,DataGridDistinctValuePopover,DataGridCellDetailForeignKey,DataGridCellDetailHexViewer,DataGridValueDiffDialog,DataGridColumnLayoutPopover,DataGridAutoRefreshClock}.vue`、`apps/desktop/src/lib/dataGrid/{gridSelection,columnFormatter,dataGridForeignKeyNavigation}.ts`。
- **Verification Gate**：
  - Vitest 覆盖 9 项选区统计边界值、AND/OR Filter Builder 双向同步与方言转义、去重弹窗、隐藏相同列、列格式化/持久化、Hex 字节与 JSON Diff；三主题视觉抽检通过。

### `WU-07`：SQL 编辑器 Web Worker、运行/事务菜单闭环、DML 预检、多结果集与多库合并执行
- **Depends On**：`WU-02`, `WU-03`
- **UI 融合锚点**：原型 `docpane-sql`、`#modal-params`、`#modal-multidb`、`#sql-hover-card`（保持 `ACTION-MAP.md` 顶部 2 行紧凑工具栏）：`运行 ▾` 下拉收纳 5 种执行模式（当前语句 / 选中 / 光标向下 / 全部脚本 / 新结果页签 + 无客户端超时选项）；`事务状态 ▾` 下拉收纳显式 `BEGIN / COMMIT(走只读门禁) / ROLLBACK / 重连会话`；补 `更多 (⋯)` 菜单（DML 变更前预览、SQL 压缩、`SELECT *` 展开、运行 SQL 文件、格式化选项）；底部输出栏**保留并升级现有 `洞察`（`ResultInsights`）**，并列 `结果 1..N | 摘要 | 洞察 | 消息 | 耗时 | 执行计划`。
- **已有复用底座（严禁重造）**：`SqlConsole.tsx` 已有 `statementResults`（多语句切换）与 `洞察` 页签；本 WU 在此基础上扩展单条语句/存储过程返回多 `ResultSet`、Web Worker 分析与多库执行。
- **Target Files**：
  - Create: `src/components/dbviews/sqlAnalysis.worker.ts`, `src/components/dbviews/sqlWorkerClient.ts`, `src/components/dbviews/sqlParameters.ts`, `src/components/dbviews/SqlParameterDialog.tsx`, `src/components/dbviews/MultiDbExecuteDialog.tsx`, `src/components/dbviews/QueryTimingPanel.tsx`
  - Modify: `src-tauri/src/db/result.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/db/drivers/{postgres,mysql,sqlserver,sqlite,duckdb,jdbc}.rs`, `src/components/dbviews/{SqlEditor,SqlConsole,ExplainPlanViewer,ResultInsights}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `QueryResult` 扩展：`result_sets: Option<Vec<ResultSetPage>>`（单语句/过程多结果集）、`messages: Vec<ServerMessage>`（捕获 PG NOTICE / MSSQL PRINT / MySQL Warnings）、`timing: Option<QueryTiming>`、`error_position: Option<{ line, column, offset }>`。
  - 新增命令：`db_preview_dml_changes(conn_id, sql)`（将 `UPDATE`/`DELETE` 重写为等价 `SELECT` 预检受影响行）与 `db_expand_wildcard(conn_id, schema, table)`（`SELECT *` 一键展开列清单）。
  - 前端 `sqlAnalysis.worker.ts` 异步承载 CST 诊断、语句范围与补全分析（带请求 `seq` 防乱序）；主线程只挂载轻量 decoration（定宽双列 Gutter `▶` 按钮、向上防遮挡 Hover 卡片、`Ctrl/Cmd+Click` 对象跳转、方言折叠、SQL 压缩）。
  - 参数化查询提取 `:name` / `${name}`（跳过字符串/注释/PG `::cast`），主按钮与 Gutter 触发统一检测未绑定参数。
  - `MultiDbExecuteDialog` 支持并发/串行执行、**按列名 UNION 合并多库查询结果并导出**，写语句支持逐目标独立 `COMMIT / ROLLBACK` 并逐库校验 `WU-02` 只读门禁。
  - 补齐 `ExplainPlanViewer.tsx` 源 SQL 展示、JSON 复制与 JSON/CSV/HTML/XLSX 导出。
- **DBX Reference**：`apps/desktop/src/components/editor/{SqlParameterDialog,MultiDbExecuteDialog,MultiSourceMergeView,QueryEditorIntentionPopup,useQueryEditorExecution,useQueryEditorHover,useQueryEditorObjectNavigation}.*`、`src-tauri/src/commands/query.rs::build_dml_change_preview_sql`、`apps/desktop/src/components/layout/{ResultSetNavigator,QueryMessagesView,QueryChart}.vue`。
- **Verification Gate**：
  - Worker 分析单测（500KB 脚本取消、`::cast` 不误判、DML 预检重写、`SELECT *` 展开）；真实 PG/MySQL/SQLite 验证多结果集、服务端消息、耗时剖析、参数化与多库合并执行。

### `WU-08`：SQL 文件库、工作区持久化、统一 `⌘K`/`⌘⇧P` 速开、双模全库搜、增强历史与 6 工具导入
- **Depends On**：`WU-07`
- **UI 融合锚点**：`SchemaBrowser.tsx` 顶部嵌入紧凑 `对象树 | SQL 库` 双态分段，保留右侧唯一 `⌘` 命令面板入口（双绑 `⌘K` 与 `⌘⇧P`）；Schema 菜单提供「全库搜索（数据内容 / 对象结构双 Tab）」；`ImportConnectionsModal.tsx` 严格支持 6 款客户端（`DBeaver / Navicat / DataGrip / Another Redis Desktop Manager / RDM / SQLark`）+ 加密本地配置备份选择性导入预览。
- **已有复用底座（严禁重造）**：
  - 升级现有 `src/components/workbench/DatabaseCommandPalette.tsx` 为统一全局速开与命令面板（**不另造第二套命令面板**）；
  - 与 `src/state/tabPersistence.ts`（应用级标签）协同实现每连接内部的二级工作台持久化（共享 `userStore` 隔离）；
  - 直接扩展 `src-tauri/src/db/history.rs` 现有 `HistoryEntry`（补 `success / affected_rows / error / activity_kind / rollback_sql`）。
- **Target Files**：
  - Create: `src-tauri/src/db/sql_library.rs`, `src-tauri/src/db/db_search.rs`, `src/components/workbench/SqlLibraryTree.tsx`, `src/components/dbviews/DatabaseSearchModal.tsx`, `src/state/dbWorkspacePersistence.ts`
  - Modify: `src-tauri/src/db/{commands,history}.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/connectionImport.ts`, `src/components/modals/ImportConnectionsModal.tsx`, `src/components/workbench/{DbWorkbench,SchemaBrowser,DatabaseCommandPalette}.tsx`, `src/components/panels/HistoryPanel.tsx`, `src/App.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - SQL 文件库命令：`db_sql_lib_list`、`db_sql_lib_save_file`、`db_sql_lib_delete_file`、`db_sql_lib_save_folder`、`db_sql_lib_search_content`、`db_sql_lib_watch_dir`（Desktop 监听本地目录，冲突推送 `db://sql-file-changed`）。
  - 双模全库搜索：`db_search_data(conn_id, schema, keyword, tables, limit_per_table, execution_id)`（数据内容搜索）+ `db_search_structure(conn_id, schema, keyword)`（跨库对象/列结构搜索），均支持 `db_cancel_metadata` 取消。
  - 增强历史与回滚：`HistoryEntry` 扩展 `success`, `affected_rows`, `error`, `activity_kind (query|data_change|schema_change|import|transfer)`, `rollback_sql: Option<String>`，支持按状态/类型/时间区间过滤与一键预览执行 `rollback_sql`（走 `WU-02` 只读门禁）。
  - 工作区恢复：持久化每连接打开标签、未敏感 SQL 草稿（受大小上限保护）、光标位置、侧栏折叠/宽度与各 Tab 独立折叠态；支持 `Ctrl/Cmd+Shift+T` 恢复最近关闭标签与退出前活跃任务防丢提示。
  - `connectionImport.ts` 补齐 DataGrip (`dataSources.xml`)、Another Redis Desktop Manager、RDM、SQLark 4 种纯函数解析器（全部置 `needsAuth = true`，零明文密码直落），新增加密本地配置备份导出与导入前预览勾选。
- **DBX Reference**：`src-tauri/src/commands/{saved_sql,list_sql_files,global_search,local_backup}.rs`、`crates/dbx-core/src/persistence/history.rs`、`crates/dbx-sql-data/src/database_search_sql.rs`、`apps/desktop/src/lib/imports/`.
- **Verification Gate**：
  - 6 款客户端导入 fixture 单测全绿；SQL 文件库 CRUD/全文检索/目录监听回归；增强历史过滤与回滚单测；双模全库搜索 SQLite/PG 实测；工作区保存/恢复与 `⌘⇧T` 单测通过。

---

## 4. Wave 2（Phase 2）：表结构设计器、Schema Diff、Data Compare 与企业级数据管道

### `WU-09`：原生真实 DDL 内省与扩展对象元数据/生命周期管理
- **Depends On**：`WU-03`
- **UI 融合锚点**：`SchemaBrowser.tsx` 按 `Capabilities` 动态展示新增节点（`物化视图`、`序列`、`自定义类型`、`事件`、`扩展`、`规则`）及 Schema/表 `...` 右键菜单（建库/删库/改库属性/Attach DB/建删 Schema/Empty vs Truncate/复制表结构+数据/刷新物化视图/表 Vacuum/依赖关系/统计信息）；`TablePane.tsx` 对象栏扩展至单行 8 项（`数据 | 列 | 索引 | 外键 | 约束 | 触发器 | 分区 | DDL`）；对象源码面板支持存储过程参数化执行。
- **Target Files**：
  - Create: `src-tauri/src/db/native_ddl.rs`, `src/components/dbviews/ProcedureRunModal.tsx`, `src/components/dbviews/ObjectDependenciesPanel.tsx`
  - Modify: `src-tauri/src/db/driver.rs`, `src-tauri/src/db/db_admin_sql.rs`（基于已有 `truncate`/`duplicate_structure` 增量扩展）, `src-tauri/src/db/commands.rs`, `src-tauri/src/db/drivers/{postgres,mysql,sqlite,duckdb,sqlserver,clickhouse,jdbc}.rs`, `src-tauri/jdbc-plugin/src/main/java/app/catio/jdbc/{CatioJdbcPlugin,SessionRuntime}.java`, `src-tauri/jdbc-plugin/src/test/java/app/catio/jdbc/CatioJdbcParityTest.java`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/workbench/{SchemaBrowser,TablePane,ObjectPane}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / Java / TS 契约**：
  - `TableStructure` 扩展结构化字段：`constraints: Vec<ConstraintDef>`、`partitions: Vec<PartitionDef>`、`options: TableOptions`、`indexes` 升级为结构化 `columns: Vec<IndexColumnDef>` + `predicate: Option<String>`。
  - `Driver` trait 新增：`async fn table_ddl(&self, schema, table, include_storage: bool) -> Result<NativeDdlResult, DbError>`（显式标注 `source: "native" | "reconstructed"`）、`async fn list_extended_objects(&self, schema) -> Result<ExtendedObjects, DbError>`（物化视图/序列/自定义类型/扩展/规则/事件/同义词）。
  - `CatioJdbcPlugin.java` 新增 `getTriggers`、`getConstraints`、`getTableDdl`（Oracle/达梦/DB2/H2 适配），完成后按 `AGENTS.md` 执行 `pwsh scripts/build-jdbc-plugin.ps1` 更新 `src-tauri/resources/catio-jdbc-plugin.jar` 并连同 Java 单测一起提交。
  - 新增管理命令：`db_create_database`, `db_drop_database`, `db_update_database_properties`, `db_attach_database`（SQLite/DuckDB）, `db_create_schema`, `db_drop_schema`, `db_empty_table`（`DELETE FROM`，区分 `db_truncate_table`）, `db_copy_table_with_data`, `db_refresh_materialized_view`, `db_vacuum_table`, `db_object_dependencies`, `db_object_statistics`, `db_table_ddl`。
- **DBX Reference**：`crates/dbx-tauri-schema/src/commands.rs`、`crates/dbx-sql-schema/src/db_admin_sql.rs`、`apps/desktop/src/components/objects/`.
- **Verification Gate**：
  - PG / MySQL / SQLite / DuckDB / SQL Server / JDBC H2 真实测试原生 DDL 输出（含 CHECK、分区、注释、storage 开关）与扩展对象/依赖/统计/Attach DB；Java 全量单测通过且 vendored JAR SHA-256 校验非空。

### `WU-10`：多变更草稿表结构设计器、可视化新建表与 SQLite 安全表重建流水线
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：原型 `tsec-struct` 与 `#struct-draft-bar`：将 `StructureView.tsx` 升级为**多变更表格草稿设计器**（保留原有元数据搜索框、匹配计数、`刷新结构`、DDL 来源条与底部表注释栏；列支持双向草稿、行级调序/删列/单行撤销、索引/外键/约束/触发器/分区/表物理属性同属一草稿态，统一底部预览并执行 Alter SQL；SQLite 表按能力门控自动提示安全重建，**非 SQLite 表禁止展示 SQLite 重建按钮**）；复用并升级现有 `CreateObjectModal.tsx` 支持可视化**新建表与新建分区表**。
- **Target Files**：
  - Create: `src-tauri/src/db/sql/table_alter.rs`, `src-tauri/src/db/sqlite_rebuild.rs`, `src/components/dbviews/structureDraft.ts`
  - Modify: `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/dbviews/StructureView.tsx`, `src/components/modals/CreateObjectModal.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 定义 `TableCreatePlan` 与 `TableStructureChangePlan`（`add_columns`, `modify_columns`, `drop_columns`, `reorder_columns`, `add_indexes`, `drop_indexes`, `add_fks`, `drop_fks`, `add_constraints`, `drop_constraints`, `table_options_patch`）。
  - 新增命令：`db_preview_create_table(conn_id, schema, plan)`、`db_apply_create_table(conn_id, schema, plan)`、`db_preview_table_alter(conn_id, schema, table, plan) -> Result<AlterPreview { statements, requiresRebuild, warnings }, DbError>` 与 `db_apply_table_alter(conn_id, schema, table, plan, expected_fingerprint)`。
  - SQLite 自动重建（`sqlite_rebuild.rs`）：检测到列类型/可空/主键/外键变更时，在单事务内生成 `PRAGMA foreign_keys=OFF → 建临时表 → INSERT SELECT → DROP → RENAME → 重建索引与触发器 → PRAGMA foreign_key_check → COMMIT`，任何一步失败完整回滚。
- **DBX Reference**：`crates/dbx-sql-schema/src/table_structure_sql/`、`crates/dbx-core/src/schema/table_structure_sql/sqlite_rebuild.rs`、`apps/desktop/src/components/structure/{TableStructureEditor,TablePhysicalOptionsEditor,DdlStorageToggle}.vue`。
- **Verification Gate**：
  - Rust 纯函数单测覆盖 PG/MySQL/MSSQL/SQLite/DuckDB 新建表/分区表与多变更 Alter SQL 生成；真实 SQLite 集成测试验证「含外键+索引+触发器表修改列类型并删主键」重建后数据/索引/触发器 100% 完整；受 `WU-02` 只读门禁保护。

### `WU-11`：Schema Diff（跨连接结构对比、双向交换、回滚脚本与依赖拓扑部署）
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：原型 `docpane-diff`（三步 Stepper：`源与目标` → `差异与 DDL` → `部署计划`；支持源/目标双向交换、表正则过滤与异名映射、横向可滚并排 DDL + 词级高亮、差异项点击切换与左勾选分离、Step 3「同步脚本 / 回滚脚本」双页签）；入口归属 Schema `...`/右键菜单；在 `<1280px` 视口下记忆折叠 Explorer 至 36px 窄栏确保 DDL 零截断。
- **Target Files**：
  - Create: `src-tauri/src/db/sql/schema_diff.rs`, `src-tauri/src/db/schema_diff_runner.rs`, `src/components/workbench/SchemaDiffPane.tsx`, `src/components/workbench/SideBySideDdlDiff.tsx`, `src/state/schemaDiffConfigs.ts`
  - Modify: `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/workbench/{DbWorkbench,SchemaBrowser}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增命令：`db_prepare_schema_diff(source_conn_id, source_schema, target_conn_id, target_schema, options) -> Result<SchemaDiffSnapshot, DbError>`（`options` 含 `selected_tables`, `include_pattern`, `exclude_pattern`, `table_mappings`, `ignore_comments`, `ignore_auto_increment`, `ignore_table_case`, `ignore_column_case`, `compare_column_order`, `compare_charset`, `refresh_metadata`）、`db_build_schema_sync_plan(diff_id, selected_object_ids, enable_rollback) -> Result<SchemaSyncPlan { orderedStatements, rollbackStatements, missingRollbackObjects, impactReport, targetFingerprint }, DbError>`、`db_deploy_schema_sync(target_conn_id, plan)`。
  - 依赖拓扑排序规则：先创建被引用父表与序列 → 再建子表与外键 → 再建索引/视图/函数/触发器；删除逆序。
  - `impactReport` 必须显式标出所有破坏性变更（`DROP TABLE`、`DROP COLUMN`、类型收窄、新增 `NOT NULL` 无默认值），取消勾选对应对象时实时更新横幅与同步脚本。
- **DBX Reference**：`crates/dbx-sql-schema/src/schema_diff/`、`src-tauri/src/commands/schema_diff.rs`、`apps/desktop/src/components/diff/SchemaDiff*.vue`。
- **Verification Gate**：
  - Rust 纯函数单测：拓扑排序（含循环引用报错）、重命名/异名映射、双向交换、回滚脚本与不可逆对象标注、破坏性影响检测；真实 PG↔PG、MySQL↔MySQL、SQLite↔SQLite 闭环验证「对比 → 部署 → 重比零差异」。

### `WU-12`：批量多表流式 Data Compare 升级（含忽略列与大表截断安全熔断）
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：原型 `docpane-compare`：升级现有 `src/components/workbench/ComparePane.tsx`（复用其既有 `truncated` 防误删基础），左侧新增多表批量列表与每表差异统计，顶部支持源/目标交换、忽略列配置、字段映射、差异类型筛选、「仅导出同步 SQL」与预览确认后再执行。
- **Target Files**：
  - Create: `src-tauri/src/db/data_compare.rs`, `src/components/workbench/CompareFieldMappingModal.tsx`, `src/state/dataCompareConfigs.ts`
  - Modify: `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/workbench/{ComparePane.tsx,compareTables.ts,compareKeys.ts}`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 将行对比下沉至后端 `db_data_compare_batch(req: BatchCompareRequest, operation_id)`（支持 `global_ignored_columns`, `table_ignored_columns`, `row_budget`, `enable_checksum`），按主键/唯一键游标分批读取（突破原 5,000 行前端窗口），支持按 `operation_id` 取消，并保留二进制 `binaryCells` 类型保真；新增 `db_build_data_compare_sync_sql(compare_id, selection)` 支持只导出 SQL 不执行。
  - **大表截断熔断硬不变量**：当 `source_truncated || target_truncated`（任一侧触及 `row_budget` 截断）时，后端强制置 `sync_eligible = false` 并**拒绝生成或执行任何同步删除/更新 SQL**，彻底杜绝因未读取全量行导致的误删风险。
  - 利用 `WU-09` 结构化 `indexes` 元数据精确判定非主键组合唯一键（非部分索引 + 全列 `NOT NULL`）才允许写入。
- **DBX Reference**：`crates/dbx-core/src/data/data_compare.rs`、`apps/desktop/src/components/diff/{DataCompareDialog,FieldMappingDialog}.vue`。
- **Verification Gate**：
  - Rust 单测覆盖忽略列（含 `unmatched_ignored_columns` 告警）与截断态 `sync_eligible=false` 拒绝生成同步 SQL；真实 SQLite/PG 集成测试 5 张表、单表 20,000 行批量对比与勾选同步；中途取消释放游标；二进制同形 hex 文本零混淆。

### `WU-13`：统一数据作业任务中心与流式后端导出重构
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：TitleBar 主题按钮左侧**条件显隐**作业队列图标 + `#pop-jobs`（仅存在运行中或近期作业时显示，按 `operationId` 追踪进度、取消留痕 `已取消` 与历史记录）；DataGrid `导出 ▾` 保留原有 5 格式轻量快捷下拉并在底部增加「高级导出…」进入流式多步导出向导（`DatabaseExportDialog.tsx`）。
- **Target Files**：
  - Create: `src-tauri/src/db/task_history.rs`, `src-tauri/src/db/streaming_export.rs`, `src/components/dbviews/DataJobsPopover.tsx`, `src/state/dataJobs.ts`
  - Modify: `src-tauri/src/db/export.rs`, `src-tauri/src/db/xlsx_export.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/dbviews/{DatabaseExportDialog,DataGrid}.tsx`, `src/components/workbench/DbWorkbench.tsx`, `src/components/shell/Sidebar.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增统一任务管理：`db_task_history_list`、`db_task_cancel(operation_id)`；统一事件 `db://task-progress`（载荷强绑定 `operationId`, `kind`, `phase`, `processedRows`, `totalRows`, `status`, `error`, `outputPath`）。
  - 流式导出命令：`db_start_export(req: StreamingExportRequest, operation_id)` 支持范围（`currentPage | selectedRows | fullQuery | fullTable | multiTable`）、格式（`sql | csv | json | markdown | html | xlsx`）、`use_native_ddl`（调用 `WU-09`）、**一致性事务快照 (`consistent_snapshot: bool`)**、**按表分文件打包 ZIP (`zip_by_table`) 与按体积分片 (`split_max_mb`)**、**每表限量抽样 (`row_limit_per_table`, `sort_col`, `desc`)**、SQL 选项（`include_create_database`, `drop_table_if_exists`, `omit_database_qualifier`, `omit_auto_increment`）、Excel 工程选项（`bigint_as_text`, `header_comment_rows`, `auto_filter`）与跳过全表 COUNT 开关。
  - Desktop 直接流式写目标文件；Web 写会话受控临时文件并通过 `GET /api/db/export-download/:token` 流式下载并在下载或超时后清理。
- **DBX Reference**：`crates/dbx-core/src/persistence/task_history.rs`、`crates/dbx-core/src/data/{database_export,table_export,query_result_export,csv_export}.rs`、`apps/desktop/src/components/export/`.
- **Verification Gate**：
  - 100 万行 SQLite/PG 流式导出峰值内存受控且支持计数期/写入期取消；分片 ZIP / `bigint_as_text` / 一致性快照单测与真库验证通过；Web 模式流式下载字节完整；任务历史重启后持久化可读。

### `WU-14`：多编码 / 新建表自动推断流式导入与 SQL 文件批量执行增强
- **Depends On**：`WU-02`, `WU-13`
- **UI 融合锚点**：升级现有 4 步向导 `TableImportDialog.tsx`（保持 `ACTION-MAP.md` 多步安全确认：`REPLACE` 强制精准重输表名，执行后停留在回执页；新增目标模式「导入已有表 / 新建表（自动推断类型并预览 DDL）」）与 `SqlFileDialog.tsx`（入口在 SQL 工具栏 `更多 ⋯`），全路径接入 `WU-02` 只读门禁与 `WU-13` 统一任务中心。
- **Target Files**：
  - Modify: `src-tauri/Cargo.toml`（**新增 `encoding_rs` 依赖**）, `src-tauri/src/db/table_import.rs`, `src-tauri/src/db/write_ops.rs`, `src-tauri/src/db/sql_file.rs`, `src-tauri/src/db/sql_file_io.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src-tauri/src/server_sql_file.rs`, `src/components/dbviews/{TableImportDialog,ImportParsingOptions,SqlFileDialog}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `ImportParseOptions` 扩展：`encoding`（`utf-8 | gbk | gb18030 | utf-16le | shift_jis`）、`sheet_name: Option<String>`、`end_row: Option<usize>`、`target_mode: Existing | CreateNewTable`（扫描前 100 行推断列类型并生成可审阅 `CREATE TABLE` DDL）、`conflict_strategy: Abort | Skip | Upsert`、`continue_on_error: bool`（失败批降级逐行采集带行号与原因的失败列表上限 1,000 条并支持导出错误行）；保持 SHA-256 预览指纹强校验，PostgreSQL 优先走 `COPY` 高速通道，写入流式分批并支持 `db_task_cancel(operation_id)`。
  - SQL 文件执行升级：`db_run_sql_files(file_paths, ...)` 多文件顺序执行、`SOURCE` / `\i` Include 展开（限相对安全目录防循环引用）、失败语句落盘独立失败日志并提供 `db_export_sql_failure_log` 导出、新增 `db_inspect_sql_file_tables` 支持从 Dump 文件勾选单表恢复。
- **DBX Reference**：`crates/dbx-core/src/data/table_import.rs`、`crates/dbx-core/src/data/sql_file_import/{includes,failure_log,table_restore}.rs`。
- **Verification Gate**：
  - GBK/GB18030 中文 CSV、多 Sheet Excel 起止行范围、新建表类型自动推断、Skip/Upsert、`continue_on_error` 错误行报告、PG `COPY` 高速写入、以及含 `\i` Include + 失败日志导出的 SQL 文件全量单测与真库回归通过。

### `WU-15`：多对象结构 + 数据跨库迁移与持久化作业树
- **Depends On**：`WU-02`, `WU-09`, `WU-13`
- **UI 融合锚点**：将现有 4 步 `DataTransferDialog.tsx` 演进为 `DbWorkbench.tsx` 内统一的 **`kind: 'transfer'` 文档标签页**（更新 `WorkbenchTab` 联合类型与 `tabIdOf`，同时保留表节点 `...` 菜单一键带入单表预选与 Schema `...` 菜单多对象迁移；原型 `docpane-transfer`：左侧可保存迁移任务树 + 右侧 3 步向导，含每表 `WHERE` 源过滤、目标表/列名大小写转换、点击 `需复核` 展开 DDL 复核、覆盖模式重输目标名确认、严格走 `WU-02` 只读门禁与 `WU-13` 统一作业中心）；SQL 控制台输出栏接入「结果集直传目标表」弹窗。
- **Target Files**：
  - Create: `src-tauri/src/db/transfer_structure_plan.rs`, `src-tauri/src/db/transfer_runner.rs`, `src/components/workbench/TransferPane.tsx`, `src/components/dbviews/TransferTaskTree.tsx`, `src/components/dbviews/QueryResultTransferModal.tsx`, `src/state/transferTasks.ts`
  - Modify: `src-tauri/src/db/transfer.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/workbench/{DbWorkbench,SchemaBrowser}.tsx`, `src/components/dbviews/{DataTransferDialog,SqlConsole}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增命令：`db_plan_transfer(req: MultiObjectTransferPlanRequest) -> Result<TransferPlanSummary { orderedObjects, typeMappings, ddlPreview, warnings, targetFingerprint }, DbError>`（支持 `table_filters: HashMap<String, String>` 每表 `WHERE` 过滤、`target_table_names` 逐表重命名、`target_table_name_case` / `target_column_name_case` 大小写转换）、`db_start_transfer(plan_id, operation_id)`。
  - 支持同实例高速通道（同 `conn_id` 下走服务端 `INSERT INTO target SELECT ...`）、跨引擎数据类型映射表（PG ↔ MySQL ↔ SQLite ↔ DuckDB ↔ MSSQL ↔ JDBC）、执行前服务端目标结构快照重验、按 `operation_id` 取消、以及查询结果集直接建表并写入目标库。
  - 持久化迁移任务库仅保存 `sourceProfileId`、`targetProfileId`、对象清单与映射规则（绝不存密码）。
- **DBX Reference**：`crates/dbx-core/src/data/transfer/{structure_plan,ddl_plan,mysql_local_copy}.rs`、`crates/dbx-core/src/data/transfer_runner.rs`、`apps/desktop/src/components/transfer/`.
- **Verification Gate**：
  - 真实完成 PG ↔ MySQL、SQLite → PG 多表（含外键依赖顺序 + 索引 + 二进制/JSONB + `WHERE` 源过滤 + 大小写转换）结构+数据端到端迁移验收；覆盖模式强制精准目标名确认与只读门禁校验；任务取消与历史记录落盘验证通过。

---

## 5. 全阶段总验收清单（Phase 0–2 结项门禁）

只有满足以下**全部**机器可检验条件，才允许声明 Phase 0–2 达标：

1. **静态与单元回归**：
   - `npx tsc --noEmit` 退出码 `0`
   - `npm run build` 退出码 `0`
   - `npm run test` 全量 Vitest 通过且覆盖全部 `WU-01`–`WU-15` 新增用例
   - `cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib` 全量通过
   - `src-tauri/jdbc-plugin` Maven 单元全量通过且 `src-tauri/resources/catio-jdbc-plugin.jar` 与最新 Java 源码同步
2. **真实数据库集成矩阵**（按 `deploy/test/README.md` 环境变量门控实测）：
   - PostgreSQL、MySQL、SQLite、DuckDB、SQL Server、JDBC/H2 六条真实路径全部通过核心闭环（SSH 隧道连库、只读阻断/限时解锁、大值分块、单元格回滚、多变更 Alter/SQLite 重建、Schema Diff 部署、批量 Data Compare、流式导出、多编码导入、多对象迁移）。
3. **双端 & 三主题 & 无回归核验**：
   - Desktop (Tauri) 与 Web Server 模式核心 RPC 与流式下载均实测通过，零跨用户越权。
   - Dawn / Amber / Grove 三主题与 `zh`/`en` 双语无硬编码色值、无缺失 i18n key、无 `ACTION-MAP.md` 重复主入口违例。
   - Catio 既有 SSH / SFTP / VNC / RDP / MCP / 25 内置 Skill / 扫描向导回归零破坏。
