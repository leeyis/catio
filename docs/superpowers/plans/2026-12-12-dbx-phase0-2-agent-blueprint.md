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
   - 必须融合进 Catio 现有外壳（`TitleBar`、`Sidebar`、`WorkbenchTabs`、`DbWorkbench`、`SchemaBrowser`、`TablePane`、`SqlConsole`、`IconRail`），**不得**破坏 SSH / SFTP / VNC / RDP / MCP / Agent / Scan / Server 多用户隔离。
   - 严格遵守 `ACTION-MAP.md`：**每个动作只有一个常驻主入口**；对象工作区保持单行页签（`数据 | 列 | 索引 | 外键 | 约束 | 触发器 | 分区 | DDL`），不得再次嵌套“结构”二级标签；严格沿用现有 `DataGrid.tsx` 两行式工具栏（行 1：表名胶囊 + 单色线性图标操作；行 2：`WHERE` / `ORDER BY` / `应用`）与底栏状态栏布局。
   - **极度克制的视觉纪律**：禁止一切纵向彩色装饰条（Vault 连接行、单元格脏标记、Toast 等均禁止左侧竖条）；保持单色灰阶主导（92%+ 中性表面与单色线性图标），DataGrid 单元格正文使用单色文本、禁用多色状态药丸和彩色类型装饰，仅在主动作/当前选中框使用唯一 `--accent-primary`，仅在 PROD 只读保护、危险确认、Diff 增删行克制使用语义色；所有可见文案极简直接，不堆砌解释性提示文本。
   - 所有新增 UI 仅使用 `src/styles/tokens.css` CSS 变量，必须通过 **Dawn / Amber / Grove 三主题**核验，同步更新 `src/i18n/zh.json` 与 `src/i18n/en.json`。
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
- **UI 融合锚点**：修复 `src/components/modals/NewConnectionModal.tsx`（第 565–630 行、第 1104–1232 行）中未接通的 DB SSH 隧道空壳（删除硬编码 `10.0.4.2:5432`）；在 Vault 侧栏卡片显示 `via <host>` 路由微标签；参考原型 `modal-conn` → `transport` 页签。
- **Target Files**：
  - Create: `src-tauri/src/db/transport.rs`, `src/state/dbTunnelProfiles.ts`
  - Modify: `src-tauri/src/db/driver.rs`, `src-tauri/src/db/mod.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/state/dbConnections.ts`, `src/components/modals/NewConnectionModal.tsx`, `src/components/shell/Sidebar.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `ConnectArgs` 新增 `#[serde(default)] pub transport: Option<DbTransportConfig>`（枚举/结构支持：`SshTunnel { host, port, user, auth_method, key_path, secret_in_memory, jump: Option<JumpSpec> }`、`Proxy { kind: Socks5 | Http, host, port, user, secret_in_memory }`、`SharedProfileRef { profile_id }`；`Debug` 必须隐藏全部 secret）。
  - `src-tauri/src/db/transport.rs` 直接复用 `crate::ssh::conn::connect_authenticated` 与 `crate::ssh::tunnel::open_local_forward` 绑定 `127.0.0.1:0`，返回 `ManagedTransport { local_port, handle }`。
  - `ManagedDriver` 包装任意 `Arc<dyn Driver>` 与 `Option<Arc<ManagedTransport>>`：`connect()` 重写目标 `host = 127.0.0.1, port = local_port`；`fork_query_session()` 复用同一 `ManagedTransport` 引用计数；`db_test_connection` 结束时立即 drop 临时隧道。
  - 新增命令：`db_test_transport(transport: DbTransportConfig, target_host: String, target_port: u16) -> Result<TransportTestResult, DbError>`。
- **DBX Reference**：`crates/dbx-types/src/models/connection.rs`（`TransportLayerConfig`）、`crates/dbx-drivers/src/db/{ssh_tunnel,proxy_tunnel,transport_layer_tunnel}.rs`。
- **Hard Invariants**：
  - 复用 Catio 已保存 SSH 主机（`sshHostId`）时，仅在连接瞬间于前端组装内存态 `SshTunnel` 凭据并传给后端；`DbProfile` 只保存 `sshHostId` / 非敏感代理 host/port。
  - JDBC sidecar 连接也走 `127.0.0.1:<local_port>`，无需改动 Java 网络层即可透明支持 Oracle/达梦/DB2 走 SSH 隧道。
- **Verification Gate**：
  - Rust 单测：隧道生命周期 Drop 释放端口、凭据 Debug 脱敏、无效代理地址 fail-closed。
  - 集成测试：利用本仓已有 SSH 测试夹具或本地 sshd 验证 `db_test_connection` + `db_connect` + `fork_query_session` + `db_disconnect` 后无遗留监听端口。
  - 前端：`npx vitest run src/components/modals/NewConnectionModal.test.tsx` + `npx tsc --noEmit`。

### `WU-02`：只读保护、临时限时写入解锁、mTLS、生产水印与连接探活
- **Depends On**：`WU-01`
- **UI 融合锚点**：`NewConnectionModal.tsx` 增加 `SSL / mTLS` 与 `生产安全与超时` 页签（原型 `modal-conn`）+ `URI 粘贴解析` + **通用自定义 JDBC** 入口；`SchemaBrowser.tsx` 顶部嵌入生产只读/限时解锁胶囊（原型 `#safety-bar` + `#modal-unlock`）；`DbWorkbench.tsx` 画布层叠可切换半透明生产水印（原型 `#prod-watermark`）；Vault 卡片显示 `PROD` 徽标与自定义色条。
- **Target Files**：
  - Create: `src-tauri/src/db/safety.rs`, `src/components/dbviews/WriteUnlockModal.tsx`, `src/services/connectionUri.ts`
  - Modify: `src-tauri/src/db/driver.rs`, `src-tauri/src/db/manager.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/db/drivers/{postgres,mysql,mongo,redis,http,jdbc,jdbc_config}.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/services/dbEngines.ts`, `src/state/dbConnections.ts`, `src/components/workbench/{DbWorkbench,SchemaBrowser}.tsx`, `src/components/modals/NewConnectionModal.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `ConnectArgs` 新增：`client_cert_path`, `client_key_path`, `read_only: bool`, `is_production: bool`, `production_databases: Vec<String>`, `connect_timeout_secs`, `query_timeout_secs`, `write_timeout_secs`, `idle_disconnect_secs`, `keepalive_interval_secs`, `init_script: Option<String>`, `custom_jdbc_url: Option<String>`, `custom_jdbc_class: Option<String>`, `custom_jdbc_jars: Vec<String>`。
  - 后端写门禁 `safety::assert_write_allowed(conn_id, target_db, sql_or_op)` 挂载在**所有写命令入口**（`db_query` 写分类语句、`db_apply_edits`、`db_exec_batch`、`db_drop_object`、`db_drop_table_child_object`、`db_rename_object`、`db_truncate_table`、`db_duplicate_table_structure`、`db_save_object_source`、`db_import_table*`、`db_transfer_table`、`db_run_sql_file*`、`db_redis_edit`）。
  - 新增命令：`db_unlock_writes(conn_id, duration_secs, reason)`、`db_lock_writes(conn_id)`、`db_write_unlock_state(conn_id)`；推送事件 `db://connection-liveness`（`{ connId, state: 'lost' | 'idle_closed', atMs }`）。
- **DBX Reference**：`crates/dbx-core/src/safety/{production_safety,write_unlock}.rs`、`crates/dbx-core/src/query/read_only_gate.rs`、`apps/desktop/src/components/connection/{ReadOnlySessionControl,ConnectionWatermarkSettings}.vue`。
- **Hard Invariants**：
  - `read_only = true` 时的写拦截必须在 Rust 后端生效；仅在内存中存在有效且未过期的 `WriteUnlockGrant` 时放行，到期自动失效。
  - `write_timeout_secs` 超时仅停止客户端等待并明确返回“未知终态，请核验目标”，**不得**宣称已回滚或自动重放。
- **Verification Gate**：
  - Rust 单测：覆盖全部 13 个写入口在 `read_only=true` 下返回 `DbError::ReadOnlyBlocked`；解锁倒计时到期自动重新拦截；mTLS 配置解析与 URI 解析单测；自定义 JDBC 连接 H2 实测。

### `WU-03`：声明式引擎能力清单与独立 `db/sql` 纯函数模块
- **Depends On**：无
- **UI 融合锚点**：无直接视觉变更；前端 `DbCapabilities` 类型与门控全面由后端单一真相清单驱动，消除前后端硬编码引擎名分支（如 `TablePane.tsx`、`StructureView.tsx`、`DbWorkbench.tsx` 中散落的 `['mongodb','elasticsearch','redis']` 判定）。
- **Target Files**：
  - Create: `src-tauri/src/db/sql/mod.rs`, `src-tauri/src/db/sql/{dialect_profile,identifiers,risk,splitter,types}.rs`
  - Modify: `src-tauri/src/db/capabilities.rs`, `src-tauri/src/db/dialect.rs`, `src-tauri/src/db/sql_file.rs`, `src-tauri/src/db/mod.rs`, `src/services/db.ts`
- **Rust / TS 契约**：
  - `Capabilities` 扩展字段：`native_ddl`, `table_designer`, `sqlite_rebuild`, `constraints`, `partitions`, `sequences`, `materialized_views`, `triggers`, `schema_diff`, `data_compare`, `structure_transfer`, `explain_plan`, `streaming_export`, `large_value_chunks`, `row_identity`。
  - `db/sql/splitter.rs` 统一服务前端/后端语句切分，补齐 **Oracle `q'[...]'` 跨块切分**、PG `$$`/`$tag$`、SQL Server `GO`、MySQL `DELIMITER` 过程体。
  - `db/sql/risk.rs` 统一提供只读/安全写/高危写/DDL 分类，供 `WU-02` 只读门禁与多库执行门禁共用。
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

### `WU-05`：DataGrid 单元格级回滚、无主键虚拟行编辑、剪贴板粘贴新增行与提取器
- **Depends On**：`WU-02`, `WU-04`
- **UI 融合锚点**：原型 `#main-dgrid` 与 `#grid-draft-bar`：已编辑单元格右上角 hover 出现 `↺ 撤销`；无主键表支持在工具栏/状态栏绑定虚拟行标识；工具栏增加 `+ 粘贴新增行`；复制菜单增加「复制为 UPDATE」与自定义提取器配置。
- **Target Files**：
  - Create: `src/components/dbviews/gridPasteParser.ts`, `src/components/dbviews/gridExtractors.ts`, `src/components/dbviews/DataGridExtractorModal.tsx`, `src/components/dbviews/VirtualRowIdPicker.tsx`
  - Modify: `src-tauri/src/db/dml.rs`, `src-tauri/src/db/write_ops.rs`, `src-tauri/src/db/drivers/{sqlite,postgres,jdbc}.rs`, `src/components/dbviews/DataGrid.tsx`, `src/components/workbench/TablePane.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `EditRequest` 新增 `#[serde(default)] pub original_cells: Vec<(String, Value)>`（启用条件更新并发保护：`WHERE pk = ? AND col = orig`，受影响行数 `!= 1` 时拒绝提交并回滚事务）。
  - 虚拟行标识：PG `ctid`、SQLite `rowid`（非 `WITHOUT ROWID`）、Oracle `ROWID` 或用户显式指定经当前表唯一索引证实的键列；无法证明唯一性时保持只读。
  - 单元格级回滚：仅删除 `edits["row:col"]` 键，不破坏同行其他列与新增行草稿；粘贴新增行先解析进 `newRows` 草稿，严禁直接写库。
- **DBX Reference**：`apps/desktop/src/components/grid/{DataGridVirtualRowIdentifier,DataGridExtractorDialog}.vue`、`apps/desktop/src/lib/dataGrid/{dataGridInsertPaste,dataGridCopyExtractor}.ts`、`crates/dbx-sql-data/src/data_grid_extractors/`.
- **Verification Gate**：
  - Vitest 覆盖单元格单格撤销、多行 TSV/CSV 粘贴转草稿、自定义提取器输出、并发修改导致受影响行数 0 回滚；真实 SQLite/PG 验证无主键表 `rowid`/`ctid` 读写。

### `WU-06`：DataGrid 可视化 Filter/Sort 构造器、列查找抽屉、外键跳转与专业值查看器
- **Depends On**：`WU-04`
- **UI 融合锚点**：原型 `#filter-popover`、`#distinct-popover`、`#grid-drawer`（3 切换页：`行记录 | 列查找 | Hex / JSON Diff`）、工具栏 `冻结首列` / `隐藏相同列` / `自动刷新`、外键单元格 `cust_8841 ↗` 跳转。
- **Target Files**：
  - Create: `src/components/dbviews/DataGridFilterBuilder.tsx`, `src/components/dbviews/DataGridDistinctPopover.tsx`, `src/components/dbviews/DataGridColumnFinder.tsx`, `src/components/dbviews/DataGridHexViewer.tsx`, `src/components/dbviews/DataGridJsonDiff.tsx`
  - Modify: `src-tauri/src/db/dialect.rs`, `src-tauri/src/db/commands.rs`, `src/components/dbviews/DataGrid.tsx`, `src/components/dbviews/ResultInsights.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增命令：`db_column_distinct_values(conn_id, schema, table, column, where_clause, limit)` 返回 `(value, count)` 供表头去重筛选弹窗使用（受 200 项上限保护）。
  - 外键跳转：复用已加载 `TableStructure.fks` 与复合 FK 元数据，点击 FK 单元格在 `DbWorkbench` 打开目标表并自动带入 `WHERE ref_col = val` 筛选条件（或侧栏快速预览）。
  - `DataGridColumnFinder` 支持固定模式、模糊查找横向滚动定位、以及批量像素列宽设置；`ResultInsights` 扩展基础柱状/折线图渲染。
- **DBX Reference**：`apps/desktop/src/components/grid/{DataGridFilterBuilder,DataGridDistinctValuePopover,DataGridCellDetailHexViewer,DataGridValueDiffDialog,DataGridAutoRefreshClock}.vue`、`apps/desktop/src/lib/dataGrid/dataGridForeignKeyNavigation.ts`。
- **Verification Gate**：
  - Vitest 覆盖 AND/OR Filter Builder SQL 生成（方言转义与防注入）、去重弹窗、隐藏相同值列、Hex 字节渲染与 JSON Diff；三主题视觉抽检通过。

### `WU-07`：SQL 编辑器 Web Worker 语义管线、Gutter 运行、参数弹窗、Hover/跳转与多结果集/多库执行
- **Depends On**：`WU-02`, `WU-03`
- **UI 融合锚点**：原型 `docpane-sql`、`#modal-params`、`#modal-multidb`、`#sql-hover-card`（保持 `ACTION-MAP.md` 顶部 2 行紧凑工具栏，不新增第 3 行工具条）。
- **Target Files**：
  - Create: `src/components/dbviews/sqlAnalysis.worker.ts`, `src/components/dbviews/sqlWorkerClient.ts`, `src/components/dbviews/sqlParameters.ts`, `src/components/dbviews/SqlParameterDialog.tsx`, `src/components/dbviews/MultiDbExecuteDialog.tsx`, `src/components/dbviews/QueryTimingPanel.tsx`
  - Modify: `src-tauri/src/db/result.rs`, `src-tauri/src/db/drivers/{postgres,mysql,sqlserver,sqlite,duckdb,jdbc}.rs`, `src/components/dbviews/{SqlEditor,SqlConsole,ExplainPlanViewer}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `QueryResult` 扩展：`result_sets: Option<Vec<ResultSetPage>>`（多结果集）、`messages: Vec<ServerMessage>`（`{ level, text, atMs }` 捕获 PG NOTICE / MSSQL PRINT / MySQL Warnings）、`timing: Option<QueryTiming>`（`{ tunnelMs, parsePlanMs, executeMs, fetchMs, totalMs }`）、`error_position: Option<{ line, column, offset }>`。
  - 前端 `sqlAnalysis.worker.ts` 异步承载 CST 诊断、语句范围与补全分析（带请求 `seq` 防乱序）；主线程只做轻量 decoration 挂载（Gutter `▶` 运行按钮、Hover 元数据卡片、`Ctrl/Cmd+Click` 对象跳转、方言区域折叠）。
  - 参数化查询提取 `:name` / `${name}`（跳过字符串/注释/PG `::cast`），弹窗填写并记住近期非敏感参数值。
  - `MultiDbExecuteDialog` 对每个目标连接并发/串行执行并逐库展示状态；遇写语句严格走各目标连接的 `WU-02` 生产只读门禁与二次确认。
  - 顺带补齐 `ExplainPlanViewer.tsx` 的 JSON 只读复制与 JSON/CSV/HTML/XLSX 导出。
- **DBX Reference**：`apps/desktop/src/components/editor/{SqlParameterDialog,MultiDbExecuteDialog,useQueryEditorHover,useQueryEditorObjectNavigation}.*`、`apps/desktop/src/lib/sql/{sqlParameters,sqlAnalysisWorker,errorPosition}.ts`、`apps/desktop/src/components/layout/{ResultSetNavigator,QueryMessagesView}.vue`。
- **Verification Gate**：
  - Worker 分析单测（含 500KB 脚本取消与 `::cast` 不误判为参数）；真实 PG/MySQL/SQLite 验证多结果集返回、服务器消息捕获、耗时结构与参数化执行。

### `WU-08`：SQL 文件库、工作区持久化恢复、全局速开 (`⌘K`)、全库搜数据与 6 款客户端导入
- **Depends On**：`WU-07`
- **UI 融合锚点**：原型 `db-explorer` 顶部的 `对象树 | SQL 库` 双态切换；TitleBar 中央 `.tb-search` 激活为 `#modal-cmdk`；Schema 菜单新增「全库搜数据」；连接导入弹窗升级为 6 款客户端选择器。
- **Target Files**：
  - Create: `src-tauri/src/db/sql_library.rs`, `src-tauri/src/db/db_search.rs`, `src/components/workbench/SqlLibraryTree.tsx`, `src/components/workbench/GlobalQuickOpen.tsx`, `src/components/dbviews/DatabaseSearchModal.tsx`, `src/state/dbWorkspacePersistence.ts`
  - Modify: `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/connectionImport.ts`, `src/components/modals/ImportConnectionsModal.tsx`, `src/components/workbench/{DbWorkbench,SchemaBrowser}.tsx`, `src/components/shell/Sidebar.tsx`, `src/App.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - SQL 文件库命令：`db_sql_lib_list`、`db_sql_lib_save_file`、`db_sql_lib_delete_file`、`db_sql_lib_save_folder`、`db_sql_lib_search_content`、`db_sql_lib_watch_dir`（Desktop 挂载本地目录，推送变更冲突事件 `db://sql-file-changed`）。
  - 全库数据搜索命令：`db_search_data(conn_id, schema, keyword, tables, limit_per_table, execution_id)`（支持 `db_cancel_metadata` 取消，基于方言安全参数化/转义查询）。
  - 工作区恢复：持久化每个连接工作台打开的标签列表、SQL 草稿（仅未敏感内容，受大小上限保护）、光标位置、侧栏宽度，重启应用自动还原；支持 `Ctrl/Cmd+Shift+T` 恢复最近关闭标签。
  - `connectionImport.ts` 新增 DataGrip (`dataSources.xml`)、Another Redis Desktop Manager、RDM、SQLark 4 种纯函数解析器（全部置 `needsAuth = true`，零明文密码直落）。
- **DBX Reference**：`src-tauri/src/commands/{saved_sql,list_sql_files,global_search}.rs`、`crates/dbx-sql-data/src/database_search_sql.rs`、`apps/desktop/src/lib/imports/`.
- **Verification Gate**：
  - 6 款客户端导入 fixture 单测全绿；SQL 文件库 CRUD/全文检索与目录监听回归；工作区保存/恢复序列化单测；全库搜数据 SQLite/PG 真实检索验收。

---

## 4. Wave 2（Phase 2）：表结构设计器、Schema Diff、Data Compare 与企业级数据管道

### `WU-09`：原生真实 DDL 内省与扩展对象元数据/生命周期管理
- **Depends On**：`WU-03`
- **UI 融合锚点**：`SchemaBrowser.tsx` 按 `Capabilities` 动态展示新增节点（`物化视图`、`序列`、`事件`、`扩展`）及数据库/Schema 级右键菜单（建库/删库/重命名库/建 Schema/删 Schema/表 Vacuum）；`TablePane.tsx` 对象栏扩展至单行 8 项（`数据 | 列 | 索引 | 外键 | 约束 | 触发器 | 分区 | 原生 DDL`）；对象源码面板支持存储过程参数化执行。
- **Target Files**：
  - Create: `src-tauri/src/db/native_ddl.rs`, `src/components/dbviews/ProcedureRunModal.tsx`
  - Modify: `src-tauri/src/db/driver.rs`, `src-tauri/src/db/db_admin_sql.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/db/drivers/{postgres,mysql,sqlite,duckdb,sqlserver,clickhouse,jdbc}.rs`, `src-tauri/jdbc-plugin/src/main/java/app/catio/jdbc/CatioJdbcPlugin.java`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/workbench/{SchemaBrowser,TablePane,ObjectPane}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / Java / TS 契约**：
  - `TableStructure` 扩展结构化字段：`constraints: Vec<ConstraintDef>`（`name, kind: Check | Unique | Primary, expression, columns`）、`partitions: Vec<PartitionDef>`（`name, strategy, boundary, rows_estimate, size_bytes`）、`options: TableOptions`（`engine, charset, collation, auto_increment, owner`）、`indexes` 升级为结构化 `columns: Vec<IndexColumnDef>` + `predicate: Option<String>`（修复此前索引列仅为不可逆字符串的缺陷！）。
  - `Driver` trait 新增：`async fn table_ddl(&self, schema, table) -> Result<NativeDdlResult, DbError>`（显式标注 `source: "native" | "reconstructed"`）、`async fn list_extended_objects(&self, schema) -> Result<ExtendedObjects, DbError>`（物化视图/序列/扩展/事件）。
  - `CatioJdbcPlugin.java` 新增 `getTriggers`、`getConstraints`、`getTableDdl`（Oracle/达梦/DB2/H2 适配），完成后按 `AGENTS.md` 执行 `pwsh scripts/build-jdbc-plugin.ps1` 更新 `src-tauri/resources/catio-jdbc-plugin.jar` 并连同 Java 单测一起提交。
  - 新增管理命令：`db_create_database`, `db_drop_database`, `db_create_schema`, `db_drop_schema`, `db_vacuum_table`, `db_table_ddl`。
- **DBX Reference**：`crates/dbx-tauri-schema/src/commands.rs`、`crates/dbx-sql-schema/src/db_admin_sql.rs`、`apps/desktop/src/components/objects/`.
- **Verification Gate**：
  - PG / MySQL / SQLite / DuckDB / SQL Server / JDBC H2 真实测试原生 DDL 输出（含 CHECK、分区、注释）与扩展对象列表；Java 全量单测通过且 vendored JAR SHA-256 校验非空。

### `WU-10`：多变更草稿表结构设计器与 SQLite 安全表重建流水线
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：原型 `tsec-struct` 与 `#struct-draft-bar`：将 `StructureView.tsx` 从单列弹窗改造为**多变更表格草稿设计器**（列、索引、外键、CHECK/UNIQUE 约束、触发器、分区、表属性同属一个草稿态，统一底部预览并执行 Alter SQL；支持粘贴列定义与复制表结构为 TSV/Markdown）。
- **Target Files**：
  - Create: `src-tauri/src/db/sql/table_alter.rs`, `src-tauri/src/db/sqlite_rebuild.rs`, `src/components/dbviews/structureDraft.ts`
  - Modify: `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/dbviews/StructureView.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 定义 `TableStructureChangePlan`（`add_columns`, `modify_columns`, `drop_columns`, `add_indexes`, `drop_indexes`, `add_fks`, `drop_fks`, `add_constraints`, `drop_constraints`, `table_options_patch`）。
  - 新增命令：`db_preview_table_alter(conn_id, schema, table, plan) -> Result<AlterPreview { statements, requiresRebuild, warnings }, DbError>` 与 `db_apply_table_alter(conn_id, schema, table, plan, expected_fingerprint)`。
  - SQLite 自动重建（`sqlite_rebuild.rs`）：检测到列类型/可空/主键/外键变更时，在单事务内生成 `PRAGMA foreign_keys=OFF → 建临时表 → INSERT SELECT → DROP → RENAME → 重建索引与触发器 → PRAGMA foreign_key_check → COMMIT`，任何一步失败完整回滚。
- **DBX Reference**：`crates/dbx-sql-schema/src/table_structure_sql/`、`crates/dbx-core/src/schema/table_structure_sql/sqlite_rebuild.rs`、`apps/desktop/src/components/structure/TableStructureEditor.vue`。
- **Verification Gate**：
  - Rust 纯函数单测覆盖 PG/MySQL/MSSQL/SQLite/DuckDB 多变更 SQL 生成；真实 SQLite 集成测试验证「含外键+索引+触发器表修改列类型并删主键」重建后数据/索引/触发器 100% 完整；受 `WU-02` 只读门禁保护。

### `WU-11`：Schema Diff（跨连接结构对比、影响报告与依赖拓扑部署）
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：原型 `docpane-diff`（三步 Stepper：`1. 源/目标与选项` → `2. 对象差异树 + 并排 DDL Diff + 高危提示横幅` → `3. 影响报告与依赖拓扑部署`）；入口归属 Schema 右键/省略号菜单（严格遵守 `ACTION-MAP.md`）。
- **Target Files**：
  - Create: `src-tauri/src/db/sql/schema_diff.rs`, `src-tauri/src/db/schema_diff_runner.rs`, `src/components/workbench/SchemaDiffPane.tsx`, `src/components/workbench/SideBySideDdlDiff.tsx`, `src/state/schemaDiffConfigs.ts`
  - Modify: `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/workbench/{DbWorkbench,SchemaBrowser}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增命令：`db_prepare_schema_diff(source_conn_id, source_schema, target_conn_id, target_schema, options) -> Result<SchemaDiffSnapshot, DbError>`、`db_build_schema_sync_plan(diff_id, selected_object_ids) -> Result<SchemaSyncPlan { orderedStatements, impactReport, targetFingerprint }, DbError>`、`db_deploy_schema_sync(target_conn_id, plan)`。
  - 依赖拓扑排序规则：先创建被引用父表与序列 → 再建子表与外键 → 再建索引/视图/函数/触发器；删除逆序。
  - `impactReport` 必须显式标出所有破坏性变更（`DROP TABLE`、`DROP COLUMN`、类型收窄、新增 `NOT NULL` 无默认值）。
- **DBX Reference**：`crates/dbx-sql-schema/src/schema_diff/`、`src-tauri/src/commands/schema_diff.rs`、`apps/desktop/src/components/diff/SchemaDiff*.vue`。
- **Verification Gate**：
  - Rust 纯函数单测：拓扑排序（含循环引用报错）、重命名识别、忽略注释/自增值选项、破坏性影响检测；真实 PG↔PG、MySQL↔MySQL、SQLite↔SQLite 闭环验证「对比 → 部署 → 重比零差异」。

### `WU-12`：批量多表流式 Data Compare 升级
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：原型 `docpane-compare`：升级现有 `src/components/workbench/ComparePane.tsx`，左侧新增多表批量列表与每表差异统计，支持字段映射弹窗、保存配置复用、基于结构化唯一索引精确解锁写入。
- **Target Files**：
  - Create: `src-tauri/src/db/data_compare.rs`, `src/components/workbench/CompareFieldMappingModal.tsx`, `src/state/dataCompareConfigs.ts`
  - Modify: `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/workbench/{ComparePane.tsx,compareTables.ts,compareKeys.ts}`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 将行对比下沉至后端 `db_data_compare_batch(req: BatchCompareRequest, operation_id)`，按主键/唯一键游标分批读取（突破原 5,000 行前端窗口），支持按 `operation_id` 取消，并保留二进制 `binaryCells` 类型保真。
  - 利用 `WU-09` 升级后的结构化 `indexes` 元数据精确判定非主键组合唯一键（非部分索引 + 全列 `NOT NULL`）才允许生成同步写 SQL。
- **DBX Reference**：`crates/dbx-core/src/data/data_compare.rs`、`apps/desktop/src/components/diff/{DataCompareDialog,FieldMappingDialog}.vue`。
- **Verification Gate**：
  - 真实 SQLite/PG 集成测试 5 张表、单表 20,000 行批量对比与勾选同步；中途取消释放游标；二进制同形 hex 文本零混淆。

### `WU-13`：统一数据作业任务中心与流式后端导出重构
- **Depends On**：`WU-02`, `WU-09`
- **UI 融合锚点**：原型 TitleBar `#jobs-pill` + `#jobs-popover`（统一显示所有流式导出/导入/迁移/SQL 文件作业，按 `operationId` 追踪进度与取消并持久留痕）；重构 `DatabaseExportDialog.tsx` 与网格导出弹窗（原型 `#modal-io` export 模式）。
- **Target Files**：
  - Create: `src-tauri/src/db/task_history.rs`, `src-tauri/src/db/streaming_export.rs`, `src/components/dbviews/DataJobsPopover.tsx`, `src/state/dataJobs.ts`
  - Modify: `src-tauri/src/db/export.rs`, `src-tauri/src/db/xlsx_export.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/dbviews/{DatabaseExportDialog,DataGrid}.tsx`, `src/components/workbench/DbWorkbench.tsx`, `src/components/shell/Sidebar.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增统一任务管理：`db_task_history_list`、`db_task_cancel(operation_id)`；统一事件 `db://task-progress`（载荷强绑定 `operationId`, `kind`, `phase`, `processedRows`, `totalRows`, `status`, `error`, `outputPath`）。
  - 流式导出命令：`db_start_export(req: StreamingExportRequest, operation_id)` 支持范围（`currentPage | selectedRows | fullQuery | fullTable | multiTable`）、格式（`sql | csv | json | markdown | html | xlsx`）、`useNativeDdl: bool`（调用 `WU-09`）、CSV 引号/NULL 选项、XLSX 多结果集/SQL 附页、最近目录记忆。
  - Desktop 直接流式写目标文件；Web 写会话受控临时文件并通过 `GET /api/db/export-download/:token` 流式下载并在下载或超时后清理。
- **DBX Reference**：`crates/dbx-core/src/persistence/task_history.rs`、`crates/dbx-core/src/data/{database_export,table_export,query_result_export,csv_export}.rs`、`apps/desktop/src/components/export/`.
- **Verification Gate**：
  - 100 万行 SQLite/PG 流式导出峰值内存受控且支持计数期/写入期取消；Web 模式流式下载字节完整；任务历史重启后持久化可读。

### `WU-14`：多编码 / Excel 工作表流式导入与 SQL 文件批量执行增强
- **Depends On**：`WU-02`, `WU-13`
- **UI 融合锚点**：升级 `TableImportDialog.tsx`（原型 `#modal-io` import 模式）与 `SqlFileDialog.tsx`，接入 `WU-13` 统一任务中心与取消。
- **Target Files**：
  - Modify: `src-tauri/Cargo.toml`（确认 `encoding_rs` 依赖）, `src-tauri/src/db/table_import.rs`, `src-tauri/src/db/write_ops.rs`, `src-tauri/src/db/sql_file.rs`, `src-tauri/src/db/sql_file_io.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/components/dbviews/{TableImportDialog,ImportParsingOptions,SqlFileDialog}.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - `ImportParseOptions` 扩展：`encoding`（`utf-8 | gbk | gb18030 | utf-16le | shift_jis`）、`sheet_name: Option<String>`、`end_row: Option<usize>`、`conflict_strategy: Abort | Skip | Upsert`；继续保持 SHA-256 预览字节+选项指纹强校验，写入流式分批并支持 `db_task_cancel(operation_id)`。
  - SQL 文件执行升级：`db_run_sql_files(file_paths, ...)` 多文件顺序执行、`SOURCE` / `\i` Include 展开（限相对安全目录并防循环引用）、失败语句自动落盘独立失败日志并提供 `db_export_sql_failure_log` 导出、新增 `db_inspect_sql_file_tables` 支持从 Dump 文件勾选单表恢复。
- **DBX Reference**：`crates/dbx-core/src/data/table_import.rs`、`crates/dbx-core/src/data/sql_file_import/{includes,failure_log,table_restore}.rs`。
- **Verification Gate**：
  - GBK/GB18030 中文 CSV、多 Sheet Excel 起止行范围、Skip/Upsert 冲突策略、以及含 `\i` Include + 失败日志导出的 SQL 文件全量单测与真库回归通过。

### `WU-15`：多对象结构 + 数据跨库迁移与持久化作业树
- **Depends On**：`WU-02`, `WU-09`, `WU-13`
- **UI 融合锚点**：原型 `docpane-transfer`（左侧可保存迁移任务树 + 右侧对象选择树、跨引擎结构计划与类型映射表、带 `operationId` 的流式进度与取消）；在 SQL 控制台输出栏接入「结果集直传目标表」入口。
- **Target Files**：
  - Create: `src-tauri/src/db/transfer_structure_plan.rs`, `src-tauri/src/db/transfer_runner.rs`, `src/components/dbviews/TransferTaskTree.tsx`, `src/components/dbviews/QueryResultTransferModal.tsx`, `src/state/transferTasks.ts`
  - Modify: `src-tauri/src/db/transfer.rs`, `src-tauri/src/db/commands.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/server.rs`, `src/services/db.ts`, `src/components/dbviews/DataTransferDialog.tsx`, `src/components/dbviews/SqlConsole.tsx`, `src/i18n/{zh,en}.json`
- **Rust / TS 契约**：
  - 新增命令：`db_plan_transfer(req: MultiObjectTransferPlanRequest) -> Result<TransferPlanSummary { orderedObjects, typeMappings, ddlPreview, warnings, targetFingerprint }, DbError>`、`db_start_transfer(plan_id, operation_id)`。
  - 支持同实例高速通道（同 `conn_id` 下走服务端 `INSERT INTO target SELECT ...`）、跨引擎数据类型映射表（PG ↔ MySQL ↔ SQLite ↔ DuckDB ↔ MSSQL ↔ JDBC）、执行前服务端目标结构快照重验、按 `operation_id` 取消、以及查询结果集直接建表并写入目标库。
  - 持久化迁移任务库仅保存 `sourceProfileId`、`targetProfileId`、对象清单与映射规则（绝不存密码）。
- **DBX Reference**：`crates/dbx-core/src/data/transfer/{structure_plan,ddl_plan,mysql_local_copy}.rs`、`crates/dbx-core/src/data/transfer_runner.rs`、`apps/desktop/src/components/transfer/`.
- **Verification Gate**：
  - 真实完成 PG ↔ MySQL、SQLite → PG 多表（含外键依赖顺序 + 索引 + 二进制/JSONB）结构+数据端到端迁移验收；覆盖模式强制精准目标名确认；任务取消与历史记录落盘验证通过。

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
