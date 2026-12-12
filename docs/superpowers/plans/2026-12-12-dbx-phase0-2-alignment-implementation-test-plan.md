# Agent 对齐、实施与测试方案：Catio ↔ DBX Phase 0–2（基于评审通过原型 `bade101`）

> **读者与用途**：本方案面向执行编码、测试、重构与验收的 **AI Agent 群体与总控 Orchestrator**，不含任何人类排期、工时或迭代估算。所有工作按 **无冲突 DAG 波次（Wave 0a → Wave 2c）**、**原子 Work Unit（`WU-01`–`WU-15`）** 与 **100% 机器可判定门禁（Exit Gate）** 编排。
>
> **上游锁定基线（Single Source of Truth）**：
> - **评审通过的交互与视觉原型**：[docs/prototypes/dbx-parity-phase0-2.html](../../prototypes/dbx-parity-phase0-2.html)（commit `bade101`，含 1:1 双模式新建/编辑连接弹窗、21 套官方数据库矢量徽标、122 个 Lucide 图标、Dawn/Amber/Grove 三主题验收通过）
> - **架构与契约蓝图（已与本方案同步修订）**：[docs/superpowers/plans/2026-12-12-dbx-phase0-2-agent-blueprint.md](./2026-12-12-dbx-phase0-2-agent-blueprint.md)
> - **全景 GAP 基线**：[docs/catio-vs-dbx-gap-2026-12-12.md](../../catio-vs-dbx-gap-2026-12-12.md)（对齐上游 DBX `main@8ba21ed6` / `v0.6.79+`）
> - **动作归属基线**：[docs/design/database-workspace-v0/ACTION-MAP.md](../../design/database-workspace-v0/ACTION-MAP.md)（结合本文 §0.2 经批准的 v0→v1 增量契约与防删减红线）

---

## 0. 执行协议、DAG 调度、跨 WU 契约与动作归属红线

### 0.1 原子 Work Unit 状态机（Agent 执行闭环）

每个 `WU-xx` 必须按以下 7 个阶段顺序推进，任一门禁非 0 退出必须停留在当前阶段修复：

```mermaid
flowchart LR
  S1["1. PREFLIGHT\n校验上游 WU 已合入\ngit merge-base 合法"] --> S2["2. RED TEST\n先写失败单测/安全测试\n标注 [新建] 并在门禁显式运行"]
  S2 --> S3["3. BACKEND & RPC\nDriver/Core → commands.rs\n→ lib.rs → server.rs → OwnedWsEventSink"]
  S3 --> S4["4. FRONTEND ALIGN\nTS Service → 1:1 对齐原型\n保留 §0.2 防删减既有能力 → zh/en"]
  S4 --> S5["5. VERIFY GATE\n本 WU 退出门禁 + 已解锁 Tier 1\n+ verify-db-ui.mjs --suite=..."]
  S5 --> S6["6. DIFF AUDIT\n零 Secret / 零越权 / 零竖条\n零 select 缺箭头 / 零未同步热点"]
  S6 --> S7["7. COMMIT\n单 WU 单 Commit\n输出 schema_version:2 回执"]
```

- **强制 TDD**：实现代码前必须先提交可复现的失败单测（Rust `--lib` + 前端 Vitest）。
- **严禁裸 `cargo test`**：本仓为 Tauri library crate（`src-tauri/Cargo.toml` 默认启用 `desktop` feature），所有 Rust 测试必须使用 `cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib` 及显式 `--test <target>`；**多个 `--lib` 过滤词必须置于 `--` 之后**（如 `--lib -- db::sql db::capabilities`），否则 Cargo CLI 会直接报 `unexpected argument`。
- **JDBC 集成测试防假绿规则**：凡执行 `--test db_jdbc_h2`，必须使用**绝对路径**注入环境变量 `CATIO_TEST_JDBC=1 CATIO_JDBC_PLUGIN_JAR="$PWD/src-tauri/resources/catio-jdbc-plugin.jar"`（Windows PowerShell 等价 `$env:CATIO_JDBC_PLUGIN_JAR=(Resolve-Path src-tauri/resources/catio-jdbc-plugin.jar).Path`；注意 `cargo test` 会将测试子进程 `cwd` 切至 `src-tauri/`，传相对路径 `src-tauri/...` 会解析成不存在的 `src-tauri/src-tauri/...`）。同时在 `WU-03` 为 `src-tauri/src/db/drivers/jdbc.rs:81` 补充 `PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/catio-jdbc-plugin.jar")` 回退路径根除脆弱性。

### 0.2 经审定原型对 `ACTION-MAP.md`（v0）的增量修订与防删减红线

#### A. 已批准的 v0 → v1 增量契约（及必须同步更新的既有测试）

| 变更点 | 现有 v0 行为 | 审定原型（`bade101`）批准增量 | 所属 WU | 需同步更新的既有测试 |
|---|---|---|---|---|
| 全局数据作业中心 | 无 | `src/components/shell/Sidebar.tsx` 的 `TitleBar` 在主题按钮左侧（`onMouseDown={e => e.stopPropagation()}` 容器内，隔离拖拽区）**条件显隐** `#btn-jobs` + 描边圆点 + `DataJobsPopover`；空闲不渲染 | `WU-13` | `Sidebar.test.tsx` / `tests/app.test.tsx` |
| 命令面板快捷键 | Explorer 标题右侧 `⌘`（`Ctrl/⌘+Shift+P`） | 保留唯一常驻 UI 入口在 Explorer 标题右侧 `⌘`，快捷键升级为 `Ctrl/⌘+K` 与 `Ctrl/⌘+Shift+P` 双绑；**禁止在 TitleBar 添加搜索框** | `WU-08` | `src/components/dbviews/DatabaseActionOwnership.test.tsx:27` |
| Explorer 顶部控件 | 单对象树 | 顶部增加紧凑 `对象树 \| SQL 库` 分段 + PROD 连接中性描边 `#ro-strip`（只读锁/倒计时解锁条）；底部连接状态条点击可直达当前连接编辑弹窗 `SSH / 代理` 页签 | `WU-01/02/08` | `SchemaBrowser.test.tsx` |
| 表对象单行页签 | 6 项：`数据 \| 列 \| 索引 \| 外键 \| 触发器 \| DDL` | 按 `Capabilities` 扩展为单行 8 项：`数据 \| 列 \| 索引 \| 外键 \| 约束 \| 触发器 \| 分区 \| DDL`（禁止二级“结构”嵌套） | `WU-09` | `src/components/workbench/TablePane.test.tsx:50` |
| Schema 菜单扩展 | `ER 图`、`数据对比`、`新建视图` | 统一收纳 Schema 级工具：`新建查询`、`新建表`、`新建视图`、`Schema Diff`、`数据对比`、`跨库迁移`、`全库搜索`、`整库导出 SQL`、`ER 图`、`Attach DB`（仅文件库）、`刷新 Schema` | `WU-08/09/11/15` | `SchemaBrowser.menus.test.tsx`、`DatabaseActionOwnership.test.tsx` |
| `SqlConsole` 工具栏与输出 | 1 项运行下拉；`结果/执行记录/执行计划/洞察` | `运行 ▾` 扩为 5 执行模式；工具栏新增低强调 `参数 (n)` 与 `多库执行`；输出栏定稿为 `结果 1..N \| 洞察 \| 消息 \| 耗时 \| 执行计划` + 右侧 `导出 / 传至目标表` | `WU-07/15` | `SqlConsole.toolbar.test.tsx:30-52`、`SqlConsole.execution.test.tsx` |
| 跨库迁移形态 | 模态 `DataTransferDialog` | 升级为 `DbWorkbench` 文档标签页 `kind: 'transfer'`（左任务树 + 右 3 步向导）；旧 `DataTransferDialog.tsx` 降级为打开 `TransferPane` 的薄转发层或迁移测试后删除，禁止双入口并存 | `WU-15` | `DataTransferDialog.test.tsx` → 迁至 `TransferPane.test.tsx` |
| 新建/编辑连接弹窗 | 单屏滚动；编辑态未隐藏双大卡片 | 新建态保留主机/数据库双大卡片 + 引擎选择器 + 4 透明背景 DB 子页签（`常规 \| SSH / 代理 \| SSL / TLS \| 安全与超时`，已启项带状态点，文件库隐藏网络/SSL 子页签）；编辑态隐藏双大卡片；主机模式无子页签 | `WU-01/02` | `NewConnectionModal.test.tsx:219`、`NewConnectionModal.fileDatabase.test.tsx` |
| Vault 连接项 | 无右键菜单与 PROD 标 | 新增右键菜单（`打开数据库/终端`、`编辑连接`、`收藏`、`新建连接`）与细描边 `PROD` 标（**零左侧竖条**） | `WU-01/02` | `Sidebar.test.tsx`、`ConnRow.test.tsx` |

#### B. 禁止按原型简化删减的既有能力红线（Protections Against Prototype Simplifications）

交互原型为聚焦演示精简了部分既有功能，执行 Agent **绝对禁止**按原型删减以下真实仓库已锁定能力：
1. **Vault（`Sidebar.tsx`）**：保持单击 DB 行打开 `DetailsPanel`（`ConnRow.test.tsx:22-29`）、保留批量删除/分组删除与折叠态最多 8 个连接图标（不缩水为 3 个）；右键菜单的「打开数据库」直接连接进入工作台。
2. **设置与历史容器**：保留全屏 `<SettingsView>`（不降级为原型小弹窗，将「自动恢复上次工作区」开关集成进 `SettingsView.tsx`）；`HistoryPanel.tsx` 保留右侧 `PanelShell` 侧栏形态（不在 `SqlConsole 更多 ⋯` 复制第二套历史弹窗）；`TitleBar` 主题按钮保持点击切换或下拉选择（需兼容现有 `tests/theme.test.ts`）。
3. **Schema / 表菜单**：Schema 菜单必留 **`ER 图`** 与 **`新建视图`**；表节点菜单必留 **`复制表名`**、**`固定标签`**、**`插入到编辑器`**、**`重命名`**、**`删除表 (DROP)`**。
4. **`SqlConsole`**：`更多 ⋯` 菜单必留 **`查找替换`**、**`编辑器设置`**、**`结构速览`**、**`清空编辑器（含确认）`**；上下文栏视图组必留 **`最大化编辑区`**、**`最大化结果区`**；执行计划必留 **`定位源 SQL`**；保留 `Statement 1 / 2` 次级结果切换语义。
5. **`DataGrid`**：保留 **CSS Grid `<div>`（`.gridrow`）** 行渲染架构（严禁改写为 `<table>/tbody tr` 破坏列宽拖拽与 `DataGrid.safety.test.tsx`）；保留内联 8 操作符（含 `IS NULL / IS NOT NULL`）与全局过滤；右键菜单必留 **`设为空字符串`** 与 **`批量编辑选中单元格`**；记录抽屉必留 **「上一行 / 下一行」导航**与字段级「查看全量」。
6. **`StructureView`**：全部 6 个结构子页签（`列/索引/外键/约束/触发器/分区`）均保留 **元数据搜索框 + 匹配计数 `x / y` + `刷新结构` + 行级删除**；「新建表」仅归属 Schema 菜单（不在 `列` 页签重复放按钮）。
7. **导入 / 导出向导步骤数**：严格遵守 `ACTION-MAP.md:60-62`——**导入保持 4 步**（文件预览 → 列映射与模式 → 确认操作 → 执行回执），**导出保持 3 步**（表与选项 → 确认操作 → 回执），严禁缩减成原型的 3 步/2 步。
8. **`NewConnectionModal`**：保留全部现有 **57 种引擎 + 新增 `custom_jdbc`**（不按原型示例缩减为 21 种）；保留 `credentialStorageEnabled === false` 告警与「前往安全设置」、`hidden` 草稿保留态、主机跳板机 `密钥文件` 认证、Serial `<datalist>`、Web 模式隐藏 `RDP/Local/Serial`；新建态**禁止预填演示值**（`host`/`name`/`user` 留空或仅 placeholder）。
9. **`ComparePane`**：**严禁将原型顶部演示按钮 `#btn-cmp-trunc`（`行上限保护` 手动切换）搬入生产代码**——截断锁定仅由后端 `source_truncated || target_truncated` 真实驱动；同时保留既有源/目标连接与 Schema 选择器及 `CompareKeyPicker`。

### 0.3 无冲突 DAG 拓扑、并行 Worktree 与共享契约冻结协议

#### A. 修订后的精确无冲突 DAG（已消除全部隐式依赖与大文件碰撞）

```mermaid
flowchart TD
  WU03["Wave 0a · WU-03\n能力清单 / db/sql(risk+splitter)\nDbError契约 / tokens+Icon / verify-db-ui"]
  WU01["Wave 0b · WU-01\nDB-over-SSH·Proxy传输层\nNewConnectionModal双模式壳"]
  WU02["Wave 0c · WU-02\nGuardedDriver全路径只读门禁\nOwnedWsEventSink / 解锁 / mTLS / 水印"]

  WU04["Wave 1a · WU-04\nDataGrid虚拟滚动(.gridrow)\nUI出口大值分块读写"]
  WU05["Wave 1b · WU-05\nDataGrid编辑增强\n事务内逐行乐观锁 / 粘贴 / JOIN回写"]
  WU07["Wave 1b · WU-07\nSQL Web Worker / 5模式运行\nDML预检 / 多结果集 / 多库合并"]
  WU06["Wave 1c · WU-06\n9项统计 / Filter-Sort双向\n外键预览 / 自动刷新 / 检查器与洞察"]
  WU08["Wave 1c · WU-08\nSQL文件库(cap-std) / 工作区恢复\n⌘K·⌘⇧P / 双模全库搜 / 6工具导入"]

  WU09["Wave 2a · WU-09\n原生DDL / 扩展对象 / 8页签\n13管理命令 / JDBC sidecar升级"]
  WU10["Wave 2b · WU-10\n多变更表结构设计器\nSQLite事务外关FK安全重建"]
  WU11["Wave 2b · WU-11\nSchema Diff拓扑对比\n服务端planId缓存与回滚脚本"]
  WU13["Wave 2b · WU-13\n统一作业中心 / TitleBar显隐\n独占快照流式导出 / ZIP分片"]
  WU12["Wave 2c · WU-12\n批量多表流式Data Compare\n忽略列 / 截断sync_eligible熔断"]
  WU14["Wave 2c · WU-14\n多编码·新建表流式导入\nPG COPY+SAVEPOINT / SQL文件增强"]
  WU15["Wave 2c · WU-15\nTransferPane文档页签\n多对象迁移 / 结果直传目标表"]

  WU03 --> WU01
  WU01 --> WU02
  WU03 --> WU02

  WU02 --> WU04
  WU04 --> WU05
  WU04 --> WU07
  WU05 --> WU06
  WU07 --> WU08

  WU02 --> WU09
  WU08 --> WU09
  WU09 --> WU10
  WU09 --> WU11
  WU09 --> WU13
  WU13 --> WU12
  WU13 --> WU14
  WU07 --> WU15
  WU09 --> WU15
  WU13 --> WU15
```

- **并行拓扑摘要**：
  - `Wave 0a`: `WU-03`（全局底座先合入，消除所有样式/图标/风险分类器/测试夹具前置依赖）
  - `Wave 0b`: `WU-01` → `Wave 0c`: `WU-02`
  - `Wave 1a`: `WU-04` → `Wave 1b`: `WU-05` ∥ `WU-07` → `Wave 1c`: `WU-06` ∥ `WU-08`
  - `Wave 2a`: `WU-09` → `Wave 2b`: `WU-10` ∥ `WU-11` ∥ `WU-13` → `Wave 2c`: `WU-12` ∥ `WU-14` ∥ `WU-15`
  - **关键去冲突设计**：`WU-04 → WU-05 → WU-06` 串行消除 `DataGrid.tsx` 三方冲突；`WU-04 → WU-07` 串行消除 `result.rs` 冲突；`ResultInsights.tsx` 内部升级唯一归属 `WU-06`；`WU-08 → WU-09` 串行消除 `SchemaBrowser.tsx` 冲突；`WU-13 → WU-12/14/15` 确保统一作业取消与进度底座先就绪。

#### B. 跨 WU 共享硬契约冻结表（在 Wave 0 锁定，下游只消费不重造）

| 共享契约 | 落地 WU | 冻结路径与接口规范 |
|---|---|---|
| **跨端结构化 `DbError`** | `WU-03` | `src-tauri/src/db/mod.rs` 统一新增变体：`HostKeyUnknown { host_port, fingerprint }`、`HostKeyMismatch { host_port, expected, actual }`、`ReadOnlyBlocked { conn_id, reason }`、`WriteTimeoutUnknownOutcome(String)`、`ConcurrencyConflict { row_index, detail }`、`FingerprintMismatch { expected, actual }`、`SyncRefusedTruncated(String)`。`src-tauri/src/server.rs` 对 `DbError` 返回 `{ "error": msg, "kind": variant, "details": obj }`（向后兼容 `error: string`）；`src/services/transport.ts` 与 `src/services/dbError.ts` 保留 `kind`/`details` 供前端统一判定 |
| **用户隔离事件通道 `OwnedWsEventSink`** | `WU-02` | `src-tauri/src/server_ws.rs` 新增 `OwnedWsEventSink { hub: Arc<WsHub>, owner_id: String }` 实现 `crate::events::EventSink`（内部调 `hub.emit_to_owner`）。**严禁**将裸 `st.ws.clone()` 传入任何 `db://` 核心函数（防止固定 topic 跨用户广播泄露）。统一事件载荷类型定义于 `src/services/dbEvents.ts`（`db://connection-liveness`、`db://sql-file-changed`、`db://task-progress`） |
| **Web Server 零本机路径 & 资源归属协议** | `WU-01/02` | ① 全部状态句柄（`handleId`/`diffId`/`compareId`/`planId`/`operationId`/`downloadToken`）采用 128-bit CSPRNG 随机生成并绑定 `owner_id: Option<i64>` + `conn_id`，内聚或挂接至 `ConnManager` 在 `remove` / `server.rs::user_delete` 确定性清理；② `server.rs` 显式校验嵌套 `req.connId` / `req.sourceConnId` / `req.targetConnId`；③ 所有二进制下载端点 `GET /api/db/.../:token` 同时校验 `authed_user` Cookie 与 `token.owner_id == user.id`；④ Web 模式禁止 `proxy_command`/`key_path`/`*_cert_path`/`custom_jdbc_jars`/`custom_jdbc_url`/任意 `sqlite`·`duckdb` 宿主路径/服务端 `SOURCE`·`\i` |
| **统一写拦截 Hook `useWriteGuard`** | `WU-02` | `src/components/dbviews/WriteUnlockModal.tsx` 导出统一 Context/Hook `useWriteGuard().runGuarded({ connId, actionLabel, risk: 'standard' \| 'high' }, fn)`；`WU-05/07/08/09/10/11/12/14/15` 全部复用，禁止各自实现只读弹窗 |
| **统一作业进度契约 `TaskProgressEvent`** | `WU-13` | `kind: 'export' \| 'import' \| 'sql_file' \| 'compare' \| 'transfer'`、`status: 'running' \| 'done' \| 'cancelled' \| 'failed'`、`operationId`、`phase`、`processedRows`、`totalRows`、`error`、`downloadToken` |

#### C. 并行 Worktree 生命周期与 Orchestrator 合并协议

- **分支与资源隔离**：每个并行 Agent 运行在独立 worktree（分支 `agent/wu-xx`），使用独立 `CARGO_TARGET_DIR`（防编译锁争用）与 `vite preview --port 0` 动态端口（防端口冲突）。
- **热点文件追加纪律**（以下文件仅允许追加分段，严禁重排已有项）：
  `src-tauri/src/lib.rs`、`src-tauri/src/db/mod.rs`、`src-tauri/src/db/commands.rs`、`src-tauri/src/db/manager.rs`、`src-tauri/src/db/driver.rs`、`src-tauri/src/db/drivers/*.rs`、`src-tauri/src/db/result.rs`、`src-tauri/src/db/sql/mod.rs`、`src-tauri/src/server.rs`、`src-tauri/Cargo.toml`、`src/styles/tokens.css`、`src/services/db.ts`、`src/services/dbError.ts`、`src/i18n/{zh,en}.json`、`src/components/shell/Sidebar.tsx`、`src/components/workbench/DbWorkbench.tsx`、`src/components/workbench/SchemaBrowser.tsx`、`src/components/dbviews/DataGrid.tsx`、`src/App.tsx`。
- **合并与回滚权**：仅 Orchestrator 负责按固定 WU 序号将并行分支串行 `rebase/merge` 至集成分支；发生热点冲突解决后**必须重跑双方 WU 的 Tier 1**；合入后若 Tier 2 失败，先 `git revert -m 1` 隔离故障 WU 再重派修复，不得在破损集成分支上解锁下一 Wave。

---

## 1. 评审通过原型 ↔ 真实代码 1:1 视觉与交互对齐契约

### 1.1 全局样式、图标与三主题硬不变量（全部由 `WU-03` 落地并由 `verify-db-ui.mjs` 机检）

1. **三主题 Token 补齐（`src/styles/tokens.css`）**：
   - 新增三主题 `--select-arrow`、`--backdrop-bg`（Dawn `rgba(15,23,42,0.34)` / Amber `rgba(10,7,4,0.62)` / Grove `rgba(2,6,4,0.66)`）、`--diff-add/del-*`、`--syn-*`。
   - 修正 Amber (`tokens.css:560-561`) 为 `--logo-tile-bg: #EFE9DF; --logo-tile-border: rgba(212,165,116,0.22)`，修正 Grove (`tokens.css:611-612`) 为 `--logo-tile-bg: #E3EFE7; --logo-tile-border: rgba(74,222,128,0.20)`，替换所有模态的 `color-mix(in srgb, var(--cta-bg) 42%, transparent)` 泛白蒙版为 `var(--backdrop-bg)`。
   - **对比度机检规则**：`verify-db-ui.mjs` 基于 WCAG 2.1 relative luminance 自动计算新增组件根容器内正文对比度 `>= 4.5:1`、次级标签 `>= 3.0:1`。
2. **`<select>` 向下箭头铁律（封杀 `a212b50` 回归）**：
   - 在 `src/styles/tokens.css` 定义全局 `select { appearance: none; background-image: var(--select-arrow); background-repeat: no-repeat; background-position: right 9px center; background-size: 12px 12px; padding-right: 28px; }`。
   - 清理现有 **9 个文件**中 `<select>` 的 `background:` 简写（改为 `background-color:`）：`NewConnectionModal.tsx:813,886`、`Sidebar.tsx:403`、`SqlConsole.tsx:696,703`、`databaseWorkspace.css:44`、`DataGrid.tsx:1308,1315,1320,1529`、`ComparePane.tsx:238`、`databaseFileFlow.css:22`、`DatabaseStructurePeek.tsx:33-34`、`ResultInsights.tsx:13`。
3. **零纵向彩色装饰条 & 单色克制**：
   - 除 `.connection-logo` / `.engine-glyph` / `PK` / `PROD` / Diff 增删色 / 危险按钮外，新增 CSS 仅允许引用 `--text-*`、`--bg-*`、`--surface-*`、`--border-*`、`--accent-primary`、`--on-accent`（静态禁止新增硬编码 hex 色值）。
   - Vault 连接项（挂载稳定选择器 `data-testid="conn-row"`）、DataGrid 脏格（`[data-testid="grid-row"] > *`）、Toast（`data-testid="db-toast"`）、抽屉卡片均禁止 `border-left-width >= 2px` 或 `::before` 伪元素彩色竖条；DataGrid 脏格采用微暖底 + 右上角 4px 点 + hover `↺`（移除 `DataGrid.tsx:1423-1434` 硬编码彩色 status 圆点与蓝色 customer_id）。
4. **自定义暗色复选框与无回退图标**：
   - `tokens.css` 全局定制 `input[type="checkbox"] { appearance: none; ... }`（checked 使用 `--accent-primary` + `--on-accent` 勾号）。
   - `src/components/Icon.tsx` 补齐全部 **7 个缺失图标**（`pin`, `rotate-ccw`, `arrow-left-right`, `bar-chart-2`, `file-text`, `panel-left-close`, 及 `SkillsPanel.tsx:331` 已调用的 **`file-plus`**），并给 `<svg>` 挂载 `data-icon={name}` 与 `data-icon-fallback={!P[name] ? 'true' : undefined}`。

### 1.2 七大界面区域 1:1 对齐矩阵

| 界面域 | 原型锚点（`bade101`） | 真实目标文件 | 1:1 对齐核心契约（结合 §0.2 防删减） | 所属 WU |
|---|---|---|---|---|
| **1. 外壳、TitleBar、Vault、IconRail** | `.titlebar`, `#vault`, `.wb-tabs`, `.rail` | `src/components/shell/Sidebar.tsx`, `src/components/workbench/WorkbenchTabs.tsx`, `src/App.tsx` | `TitleBar` 在非拖拽区条件显隐 `#btn-jobs`（兼顾 macOS `paddingLeft: 70` 与 Server 隐藏窗口按钮）；`WorkbenchTabs` `+` 触发新建模式且 `initialKind` 跟随 Vault 当前过滤；Vault 新增右键菜单与细描边 `PROD` 标，保持 DB 单击进 `DetailsPanel` / 批量删除 / 折叠 8 图标；`IconRail` 10+1 零改动 | `WU-01`, `WU-02`, `WU-13` |
| **2. 新建 / 编辑连接弹窗** | `#modal-conn` (`.conn-modal`) | `src/components/modals/NewConnectionModal.tsx`, `ImportConnectionsModal.tsx`, `src/services/dbEngines.ts`, `src/services/logos.ts` | `620px` / `18px` 圆角；新建态显示 `新建连接` + `↓ 导入` + 主机/数据库双大卡片（active `2px` 边并减 `1px` padding 零抖动）；编辑态隐藏双大卡片显示 `编辑连接` + `PROD` 标并明确编辑态保存仅更新档案（若连接活跃则提供重连提示，同步更新 `NewConnectionModal.fileDatabase.test.tsx`）。DB 模式：57 引擎 + `custom_jdbc`（带单色 JDBC SVG 图标）、`EngineGlyph` 垫底 `--logo-tile-bg`、可搜索分组下拉、JDBC 驱动下载/导入卡、`粘贴 URI`、4 透明子页签（文件库隐藏 `SSH/代理` 与 `SSL/TLS`）；`SSH / 代理` 还原原生开关卡片 + 3 模式 + Vault 主机卡 + 实时路由（未填 host 显示 `<host>:<port>`，零 `10.0.4.2` 硬编码）；`SSL / TLS` 明确 `sslMode` 与 `sslNoVerify` 联动（`disable` 禁用证书框，`verify-full/ca` 自动取消 `sslNoVerify`）；密码框带 `lock` 图标 + focus 环；主机 7 协议 + 密钥/2FA + `ProxyJump` 保留跳板密钥认证与 Serial `<datalist>` | `WU-01`, `WU-02`, `WU-08` |
| **3. Explorer & 只读条** | `#db-explorer`, `#ro-strip`, `#modal-unlock` | `src/components/workbench/SchemaBrowser.tsx`, `WriteUnlockModal.tsx`, `SqlLibraryTree.tsx`, `DatabaseCommandPalette.tsx` | 标题栏唯一 `⌘`（`⌘K`/`⌘⇧P` 双绑）；`对象树 \| SQL 库`（文件副标题显示连接/Schema 绑定 + 顶部 `+` 新建文件）；中性 `#ro-strip` 锁定/倒计时条；顶层 `#modal-unlock`（`z-index: 120`）不销毁下层预览；Schema/表菜单含全部新增与既有动作；连接级白名单正则先过滤，树内漏斗（保留「全选/清空」）在其结果上临时过滤；底部连接条点击经 `onEditConnection('transport')` 直达隧道配置 | `WU-01`, `WU-02`, `WU-08`, `WU-09` |
| **4. 表工作区与 DataGrid** | `#docpane-table`, `#main-dgrid`, `.dg-status`, `#dg-drawer` | `TablePane.tsx`, `DataGrid.tsx`, `DatabaseRecordInspector.tsx`, `DatabaseValueInspector.tsx`, `ResultInsights.tsx` | 单行 8 页签；2 行工具栏 + 自动刷新间隔拆分按钮（`关闭/5s/15s/30s`，有草稿或请求中自动暂停）；CSS Grid `.gridrow` 虚拟滚动 + 固定列 track 防 `BYTEA` 截断；`⌘F` 查找替换条 + `⌘S` 预览提交；单元格右上角 4px 点 + hover `↺` + `⌘Z`；右键含「按此值筛选」/「设为空字符串」/「批量编辑」；外键点文字选中、点 `↗` 内联预览；多格选中底栏浮现 9 项统计芯片；状态栏外链打开 `Hex/JSON`；右侧 `记录（保留上下行导航） \| 列查找 \| Hex / JSON` 抽屉 | `WU-04`, `WU-05`, `WU-06`, `WU-09` |
| **5. SQL 控制台与输出** | `#docpane-sql`, `#sql-hover-card`, `#modal-params`, `#modal-multidb` | `SqlConsole.tsx`, `SqlEditor.tsx`, `ExplainPlanViewer.tsx`, `MultiDbExecuteDialog.tsx` | 2 行工具栏：`运行 ▾`（5 模式，默认/`:hover`/`[aria-expanded="true"]` 显式保持 `--accent-primary`/`--on-accent`）+ `执行计划/格式化/参数(n)/多库执行/保存/⋯（含既有4项+DML预检/SELECT*展开/压缩/运行SQL文件）` + `事务状态 ▾`；上下文栏 `连接名（切库同步）/schema/LIMIT/超时` 全带向下箭头 + 分栏与最大化按钮；CodeMirror 双列 Gutter `▶` + `.param-tok` 高亮 + 波浪诊断 Quick Fix + 向上防遮挡 Hover；输出栏 `结果 1..N \| 洞察 \| 消息 \| 耗时 \| 执行计划` + `导出 / 传至目标表`（打开 `QueryResultTransferModal`） | `WU-07`, `WU-15` |
| **6. 结构设计 / Diff / 对比 / 迁移** | `#tsec-struct`, `#docpane-diff`, `#docpane-compare`, `#docpane-transfer` | `StructureView.tsx`, `src/components/dbviews/CreateObjectModal.tsx`, `SchemaDiffPane.tsx`, `ComparePane.tsx`, `TransferPane.tsx` | **结构设计器**：6 子页签均留搜索/计数/刷新/行级删；统一草稿条；SQLite 重建按钮仅 `capabilities.sqliteRebuild === true` 渲染。<br>**Schema Diff**：3 步 Stepper + 交换 + 勾选实时联动风险横幅 + 横向可滚词级并排 Diff + Step 3 `同步/回滚` 双页签及 `missingRollbackObjects` 告警条 + `<1280px` 协同 `effectiveCollapsed` 记忆折叠 Explorer。<br>**Data Compare**：左多表批量树 + 保留连接/Schema 选择与 `CompareKeyPicker` + 忽略列 + 真实后端截断横幅禁写（**禁止演示按钮 `#btn-cmp-trunc`**）。<br>**Transfer**：`kind: 'transfer'` 文档标签页（左任务树 + 右 3 步向导 + 每表 `WHERE` + 大小写 `<select>` + `需复核` DDL 弹窗 + 覆盖模式重输目标名门禁） | `WU-10`, `WU-11`, `WU-12`, `WU-15` |
| **7. 流式导入/导出与作业中心** | `#modal-io`, `#pop-jobs` | `DatabaseExportDialog.tsx`, `TableImportDialog.tsx`, `SqlFileDialog.tsx`, `DataJobsPopover.tsx` | **导出保持 3 步**（表与选项 → 确认 → 回执，支持原生 DDL、独占快照、按表/分片 ZIP、限行、BigInt 转文本、第二行注释）；**导入保持 4 步**（预览 → 列映射与模式 [已有表/新建表推断] → 确认 [`REPLACE` 强制重输表名] → 回执 [失败行导出，无二次执行按钮]）；作业队列实时进度 + 可取消留痕 `已取消` | `WU-13`, `WU-14` |

---

## 2. 逐 Work Unit 实施对齐与 5 层机器验收矩阵（`WU-01`–`WU-15`）

> **图例**：退出门禁命令中 `[已有]` 表示仓库现存测试文件，`[新建]` 表示本 WU 按 TDD 创建的测试文件；每个 WU 在 L1–L4 正文提到的全部测试都已纳入本 WU 退出门禁命令中，杜绝漏跑。

---

### Wave 0a（全局前置底座）

#### `WU-03`：声明式能力清单、`db/sql` 纯函数、结构化 `DbError`、样式/图标底座与 `verify-db-ui` 脚手架
- **依赖**：无（最先合入，为全部后续 WU 解锁无冲突底座）
- **原型对齐锚点**：§1.1 全部全局 CSS Token、`<select>` 箭头、暗色复选框、暖/森暗色 `--logo-tile-bg`、`--backdrop-bg`、7 个缺失图标 + `data-icon-fallback`；消除前端硬编码引擎名分支。
- **实施顺序**：
  1. **后端**：新建 `src-tauri/src/db/sql/{mod,dialect_profile,identifiers,risk,splitter,types}.rs`（从 `sql_file.rs` 抽离流式 `SqlStatementSplitter` 并补齐 Oracle `q'[...]'` 跨块与 MSSQL `GO`；`risk.rs` 识别可写 CTE、多语句、DDL、非 SQL 写分派接口）；扩展 `src-tauri/src/db/capabilities.rs`（新增 16 字段含 `mtls`、`sqlite_rebuild`、`native_ddl` 等，SQL Server 显式 `mtls: false`）；扩展 `src-tauri/src/db/mod.rs` 冻结 §0.3B 全部 7 个结构化 `DbError` 变体并在 `src-tauri/src/server.rs:359-362` 将 `dispatch()` 升级为返回结构化 `InvokeError` JSON `{ error, kind, details }`；在 `src-tauri/src/db/drivers/jdbc.rs:81` 增加 `PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/catio-jdbc-plugin.jar")` 回退路径。
  2. **前端底座**：更新 `src/services/transport.ts`、`src/services/dbError.ts`、`src/services/db.ts`（`DbCapabilities`）；将 `TablePane.tsx`、`StructureView.tsx`、`DbWorkbench.tsx`、`SchemaBrowser.tsx` 中的硬编码引擎判断切至 `capabilities`；更新 `src/styles/tokens.css`、清理 9 个现有组件的 `<select>` `background:` 简写及 17 个模态/样式文件中的 `color-mix(--cta-bg)` 蒙版（改用 `var(--backdrop-bg)`）；给 `Sidebar.tsx::ConnRow` 挂 `data-testid="conn-row"`、给 `NewConnectionModal.tsx::EngineGlyph` 挂 `className="engine-glyph"`、给数据库 toast 挂 `data-testid="db-toast"`；补齐 `src/components/Icon.tsx` 7 个缺失图标（含 `file-plus`）与 `data-icon-fallback`；扩展 `tests/i18n.test.ts`（叶子 key 对称差、类型一致、`{{var}}` 占位符集合一致、无空串/`TODO`）；新建 `scripts/verify-db-ui.mjs`（支持 `--mode=server|desktop` 与 `--suite=base|wave0|wave1|wave2|all`）。
- **5 层验收用例**：
  - **L1**：`db::sql::splitter::tests`（PG `$tag$`、MySQL `DELIMITER`、Oracle `q'[a;b]'` 跨 16B chunk、MSSQL `GO`）；`db::sql::risk::tests`（可写 CTE、多语句夹带、注释绕过）；`db::capabilities::tests`（11 协议族快照断言）；`db::tests::structured_error_roundtrip`；`tests/i18n.test.ts`（key + 类型 + `{{var}}` 全对等）。
  - **L2**：`tests/icon.test.tsx`（断言 7 个新图标渲染真实路径 + 静态扫描全 `src/` `<Icon name="...">` 零未定义项）；`TablePane.test.tsx` / `StructureView.test.tsx`（能力驱动门控）。
  - **L3**：回归 `db_sql_file_execution`, `db_sql_stream`, `db_parity`, `db_extended_parity`。
  - **L4**：`server_db.rs` 校验 `db_connect` 返回的 `capabilities` `camelCase` 字段完整，及 `server.rs` 透传结构化 `DbError` `{ error, kind, details }`。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=base` 验证 Dawn/Amber/Grove 三主题下：0 console/pageerror、100% `<select>` 带 `--select-arrow`、`svg[data-icon-fallback="true"] === 0`、暗色 `--logo-tile-bg` 非冷白、暗色 `--backdrop-bg` 非发白、自定义 checkbox `appearance === 'none'`。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::sql db::capabilities db::tests
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_sql_file_execution --test db_sql_stream --test db_parity --test db_extended_parity --test server_db
  npx vitest run tests/icon.test.tsx tests/i18n.test.ts src/components/workbench/TablePane.test.tsx src/components/dbviews/StructureView.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=base
  ```

---

### Wave 0b & 0c（传输层与全链路安全护栏）

#### `WU-01`：DB-over-SSH / Proxy 传输层与 1:1 双模式 `NewConnectionModal` 壳体
- **依赖**：`WU-03`
- **原型对齐锚点**：`#modal-conn` 新建/编辑双模式框架（主机/数据库双卡片、编辑态隐藏双卡片、4 透明 DB 子页签壳体、`常规` + `SSH / 代理` 页签、原生隧道开关卡片、3 模式分段、Vault 主机卡片、动态路由预览无硬编码 `10.0.4.2`、`EngineGlyph` 垫底 `--logo-tile-bg`）；`WorkbenchTabs` `+` 联动新建模式；Vault 右键菜单；Explorer 底栏点击直达隧道编辑。
- **实施顺序**：
  1. `src-tauri/src/ssh/tunnel.rs` 抽出 `open_local_forward_on_handle`；`ssh/conn.rs` 补充跳板机 `known_hosts` 校验；`ssh/import.rs` 扩展 `ProxyCommand` 解析（仅 Desktop 且拒绝 `%h`/`%p` shell 元字符，禁止 `sh -c`）。
  2. 新建 `src-tauri/src/db/transport.rs`：`DbTransportConfig`（`Debug` 全脱敏）、调 `ssh::conn::connect_checked` 校验 `trusted == false` 时立即断连并返回 `DbError::HostKeyUnknown`、实现非 HTTP 驱动的 SOCKS5 (RFC 1928/1929) 与 HTTP CONNECT 本地转发器、`ManagedTransport`（`CancellationToken` 同时终止 accept 循环与活跃桥接任务 + 双句柄 `Drop`）、`ManagedDriver`（转发全部 20+ `Driver` 方法且 `fork_query_session` 继续包裹同一 `Arc<ManagedTransport>`）；`ConnectArgs` 增加内部逻辑字段 `tls_server_name: Option<String>`（重写为 `127.0.0.1:<port>` 前保留原始域名供 `verify-full` SNI 校验）。
  3. Web Server 强隔离（`server.rs`）：拒绝 `proxy_command` / `key_path`；强制 `local_port = 0`；登记活跃隧道端口并禁止其他用户经 `db_connect` 蹭连本机回环隧道端口；同步更新 `tests/database-lab/run.ps1` 的 `$targets` 追加 `db_transport_tunnel`。
  4. 注册 `db_test_transport` 与更新 `ConnectArgs.transport` 于 `commands.rs` → `lib.rs` → `server.rs` → `src/services/db.ts`（含 `dbConnectArgsFromProfile`）。
  5. 新建 `src/state/dbTunnelProfiles.ts`，升级 `NewConnectionModal.tsx`（文件库隐藏 `SSH/代理` 与 `SSL/TLS`；新建态零演示预填；明确编辑态保存更新档案）、`Sidebar.tsx`、`WorkbenchTabs.tsx`、`SchemaBrowser.tsx`、`App.tsx`。
- **5 层验收用例**：
  - **L1**：`db::transport::tests`（`Debug` 脱敏、无效代理 fail-closed、`ProxyCommand` 元字符拒绝）；`dbConnections.test.ts`（`DbProfile` 零凭据落盘）。
  - **L2**：`NewConnectionModal.test.tsx` `[已有]` + `NewConnectionModal.fileDatabase.test.tsx` `[已有]`：① `+` 入口进入新建态显双大卡片、编辑态隐藏并回填；② 文件库隐藏网络/SSL 页签；③ SSH 隧道 3 模式路由动态同步且无 `10.0.4.2`；④ 复用 Vault 主机测试连调 `db_test_transport`。
  - **L3**：`src-tauri/tests/db_transport_tunnel.rs` `[新建]`，复用 **`common::test_server::start_forwarding().await`**（严禁调仅回显的 `start()`）：① 未知指纹 `trusted=false` 立即断连返 `DbError::HostKeyUnknown`；② 篡改 `known_hosts` 返 `HostKeyMismatch`；③ 信任后经隧道转发至本地 TCP/SQLite-HTTP 或 Docker PG（env-gated）完成 `db_test_connection` + `db_connect` + `fork_query_session` + `db_disconnect`，断言 `Drop` 后本地端口立即 `ConnectionRefused`；④ 保留 `tls_server_name` 验证隧道 + TLS SNI 不失效；⑤ JDBC 路径确认走 `127.0.0.1:<local_port>`。
  - **L4**：`server_tunnel.rs` `[已有]` + `server_isolation.rs` `[已有]`（新增 `alice_and_bob` 双非 admin 用户夹具）：① Web 模式传 `proxy_command`/`key_path` 直接拒绝；② Bob 无法引用 Alice 的 `sshHostId` 或蹭连 Alice 的 `127.0.0.1:<tunnel_port>`。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave0-conn` 验证新建（DB/Host）与编辑态三主题渲染、所有 `<select>` 箭头、`EngineGlyph` 暗色对比度、卡片切换高度稳定 `<= 1px`。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::transport
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_transport_tunnel --test ssh_tunnel --test ssh_conn --test server_tunnel --test server_db --test server_isolation
  npx vitest run src/components/modals/NewConnectionModal.test.tsx src/components/modals/NewConnectionModal.fileDatabase.test.tsx src/state/dbConnections.test.ts src/services/db.test.ts tests/i18n.test.ts
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave0-conn
  ```

#### `WU-02`：`GuardedDriver` 全路径只读门禁、`OwnedWsEventSink`、限时解锁、mTLS、水印与自定义 JDBC
- **依赖**：`WU-01`, `WU-03`
- **原型对齐锚点**：`#modal-conn` 补齐 `SSL / TLS`（含 `sslMode` 与 `sslNoVerify` 联动）与 `安全与超时` 页签、`粘贴 URI`、通用 `自定义 JDBC`（带单色 JDBC SVG）、不保存密码、可见库白名单正则、初始化 SQL；`#ro-strip` 中性只读条；顶层 `#modal-unlock`（`z-index: 120`）；按连接动态命名的 `#prod-watermark`；Vault `PROD` 细描边标。
- **实施顺序**：
  1. **事件与只读安全双底座**：`src-tauri/src/server_ws.rs` 实现 `OwnedWsEventSink`；新建 `src-tauri/src/db/safety.rs`（`ConnectionSafetyState` 与内存 `WriteUnlockGrant { expires_at, reason, audit_id }` 内聚进 `ConnManager`，`remove` 时立即撤销租约）与 **`GuardedDriver`**（在 `ConnManager::insert` 包裹全部驱动，结构性拦截 `query`/`exec_batch`/`transaction_command`/`fork_query_session` 等写调用，按 `DatabaseType` 分派：SQL 走 `WU-03` `db::sql::risk` fail-closed；Redis 走只读命令白名单；Mongo 拒绝写变体及含 `$out`/`$merge` 的 `Aggregate`；ES 仅允许 `GET`/`SELECT`/`POST /*/_search`/`POST /_sql`）。
  2. **全写链路闭环**：在 `commands.rs`、`src-tauri/src/server.rs:893-1211`（全部 10+ 独立写分支）、`server_sql_file.rs` 以及 **`src-tauri/src/mcp/core.rs`（`tool_query_sql` 强制只读防多语句/可写 CTE + `tool_write_sql` 校验单语句且走 `assert_write_allowed` + `tool_insert_rows`）** 统一强制执行只读门禁。
  3. **驱动与 Web 路径红线**：扩展 PG/MySQL/HTTP(`reqwest::Identity::from_pem`)/Mongo(先补基础 TLS + `0600` 合并 PEM)/Redis/JDBC 支持 mTLS，**`sqlserver.rs`（`tiberius 0.12.3` 不支持客户端证书）显式 fail-closed 返回 `DbError::Unsupported`**；仅对 `supports_query_cancel() == true` 引擎透传客户端查询超时（避免瘫痪 7 类无取消引擎）；`QuerySessions` 独立记录 `tx_started_at`（不受 `ping` 刷新）实现 300s 自动 `ROLLBACK` 并标记 `AutoRolledBack`；`idle_disconnect_secs` 排除有活跃会话/作业的连接；`server.rs` 拒绝 `ca/client_cert/client_key_path`、`custom_jdbc_jars/url` 及任意宿主 `sqlite`/`duckdb` 文件路径（Web 仅 `:memory:` 或 `cap-std` 用户沙箱并排除 `catio.db` + DuckDB `enable_external_access = false`）；`db://connection-liveness` 经 `OwnedWsEventSink` 推送；更新 `tests/database-lab/run.ps1` 追加 `db_read_only_gate`。
  4. 注册 `db_unlock_writes`, `db_lock_writes`, `db_write_unlock_state`, `db_connection_parameters`, `db_change_expired_password`, `db_test_connection_info` 并完成四层同步。
  5. 前端新建 `src/services/connectionUri.ts`、`src/services/dbEvents.ts`、`src/components/dbviews/WriteUnlockModal.tsx`（含 `useWriteGuard` Hook）；在 `dbEngines.ts` + `logos.ts` 注册 `custom_jdbc`（单色 JDBC SVG，保持 `dbEngines.test.ts` 全绿）；在 `dbConnections.ts` 透传 `prod`/`readOnly`/`watermark`；扩展 `schemaFilter.ts`；更新 `NewConnectionModal.tsx`、`SchemaBrowser.tsx`、`DbWorkbench.tsx`、`Sidebar.tsx`。
- **5 层验收用例**：
  - **L1**：`db::safety::tests`（SQL 可写 CTE、Redis `SET`/`DEL`、Mongo `$out`/`$merge`、ES `POST /_bulk`、超时自动重锁、MSSQL mTLS fail-closed）；`src/services/connectionUri.test.ts` `[新建]`；`src/state/schemaFilter.test.ts` `[已有]`。
  - **L2**：`src/components/dbviews/WriteUnlockModal.test.tsx` `[新建]`（挂起意图保留、顶层模态不毁下层预览、低危续跑 vs 高危二次确认、`savePassword=false` 必询密码）；`src/services/dbEngines.test.ts` `[已有]`；`NewConnectionModal.test.tsx` `[已有]`（`sslMode` 与 `sslNoVerify` 互斥、`custom_jdbc`、`粘贴 URI`）。
  - **L3**：`src-tauri/tests/db_read_only_gate.rs` `[新建]`（表驱动覆盖 Desktop Core + Web `/api/invoke` 全部写命令与非 SQL 写操作，验证 `read_only=true` → `DbError::ReadOnlyBlocked` → `db_unlock_writes(2s)` 放行 → 到期自动重新阻断 → 同库双 `connId` 解锁互不串扰 → `db_disconnect` 立即清除租约）；`CATIO_TEST_JDBC=1 CATIO_JDBC_PLUGIN_JAR="$PWD/src-tauri/resources/catio-jdbc-plugin.jar"` 实测自定义 JDBC 连 H2；手动事务超时自动 `ROLLBACK`。
  - **L4**：`server_mcp.rs` `[已有]` 新增断言 `tool_query_sql` 拒绝写/多语句/可写 CTE 及 `tool_write_sql`/`tool_insert_rows` 受只读拦截；`server_ws.rs` `[已有]` + `server_isolation.rs` `[已有]`（`alice_and_bob` 非 admin）：① 验证 `OwnedWsEventSink` 严格隔离 `db://connection-liveness` 不向他用户广播；② Bob 无法对 Alice 的连接调 `db_unlock_writes`；③ Web 端禁止 `sqlite` 打开 `catio.db` 或传 `custom_jdbc_jars`。
  - **L5**：`node scripts/verify-db-ui.mjs --mode=server --suite=wave0-ro` 与 `--mode=desktop --suite=wave0-ro` 验证 `#ro-strip` 锁定/倒计时双态、`#prod-watermark`（`opacity ∈ [0.04, 0.14]` 且 `pointer-events: none`）、Vault `PROD` 零左侧竖条。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::safety db::sql::risk
  CATIO_TEST_JDBC=1 CATIO_JDBC_PLUGIN_JAR="$PWD/src-tauri/resources/catio-jdbc-plugin.jar" cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_read_only_gate --test db_jdbc_h2 --test server_mcp --test server_database_workflows --test server_sql_file --test server_isolation --test server_ws
  npx vitest run src/services/connectionUri.test.ts src/services/dbEngines.test.ts src/state/schemaFilter.test.ts src/components/dbviews/WriteUnlockModal.test.tsx src/components/modals/NewConnectionModal.test.tsx src/components/modals/NewConnectionModal.fileDatabase.test.tsx tests/i18n.test.ts
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --mode=server --suite=wave0-ro && node scripts/verify-db-ui.mjs --mode=desktop --suite=wave0-ro
  ```

---

### Wave 1（高频核心体验：DataGrid / SQL 编辑器 / SQL 文件库 / 工作区）

#### `WU-04`：DataGrid 双向虚拟滚动（沿用 `.gridrow`）与 UI 出口大字段流式分块读写
- **依赖**：`WU-02`, `WU-03`
- **原型对齐锚点**：`#main-dgrid` 固定列宽 track（`BYTEA · 42.8 KB` / `TEXT · ...` 胶囊绝不撑破或裁切）、点击大值胶囊在右侧抽屉按块查看或下载。
- **实施顺序**：
  1. 新建 `src-tauri/src/db/large_value.rs`（`LargeValueStore` 内聚进 `ConnManager`：128-bit CSPRNG `handleId`、绑定 `owner_id` + `conn_id` + TTL + 总内存预算 LRU、在 `ConnManager::remove` / `server.rs::user_delete` 清理）。
  2. **完整性红线**：保持 `Driver::query` / `table_data` 返回完整原始值；仅在 UI 展示型 RPC 出口（`db_query`, `db_query_page`, `db_table_preview`, `db_table_query`）调用 `ConnManager::externalize_large_values(conn_id, owner_id, &mut result, 64 * 1024)`，确保导出/迁移/比对/MCP 永不拿到截断值。
  3. 注册 `db_read_large_value_chunk`, `db_download_large_value`（Desktop 写指定路径；Web 禁用路径，改发随机 `downloadToken` 走 `GET /api/db/large-value/:token` 校验 Cookie + `owner_id`）, `db_release_large_value` 于四层。
  4. 新建 `src/components/dbviews/gridVirtualizer.ts` 并在 `DataGrid.tsx` **沿用 CSS Grid `.gridrow`（`data-testid="grid-row"`）** 实现虚拟化滚动与无限滚动切换。
- **5 层验收用例**：
  - **L1**：`db::large_value::tests`（LRU 淘汰、TTL 过期、`disconnect` 清理、`offset+length` 越界钳制、原始导出路径未截断）；`src/components/dbviews/gridVirtualizer.test.ts` `[新建]`（10,000 行 × 80 列窗口与 overscan）。
  - **L2**：`DataGrid.test.tsx` `[已有]` + `DataGrid.binary.test.tsx` `[已有]`：mock 滚动容器 `clientHeight = 600` 后，断言 10,000 行数据集挂载的 `[data-testid="grid-row"]` 数量满足 `> 0 && < 120`（防 0 行假绿），且更新 `scrollTop` 后挂载行索引窗口准确滑动。
  - **L3**：`db_binary_engines` `[已有]` + `db_sqlite` `[已有]` 插入 2 MiB `BLOB`，按 64 KiB 分块读取拼装后校验 SHA-256 100% 一致；`db_disconnect` 后读旧 `handleId` 返明确失效错误。
  - **L4**：`server_isolation.rs` `[已有]`（`alice_and_bob`）断言 Bob 用 Alice 的 `handleId` 或 `GET /api/db/large-value/:token` 均返 `403/404`；Web 模式传本地 `path` 被拒绝。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave1-grid` 验证 `1440×900` 与 `1280×800` 下 `BYTEA` 胶囊零裁切、程序化滚动后表头与行首列 `getBoundingClientRect().left` 偏差 `<= 1px`。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::large_value
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_binary_engines --test db_sqlite --test server_isolation
  npx vitest run src/components/dbviews/gridVirtualizer.test.ts src/components/dbviews/DataGrid.test.tsx src/components/dbviews/DataGrid.binary.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave1-grid
  ```

#### `WU-05`：DataGrid 编辑深度增强（事务内乐观锁 / 回滚 / 粘贴 / 查找替换 / 虚拟行标识 / 条件更新 / JOIN 回写 / 提取器）
- **依赖**：`WU-02`, `WU-04`（与 `WU-07` 并行）
- **原型对齐锚点**：脏单元格右上角 4px 琥珀点 + hover `↺` + `⌘Z`（复用已有 `revertCell`，零左侧竖条）；底栏右下角三色变更点；`⌘F` 查找替换条；`⌘S` 提交预览；`⌘V` 粘贴转草稿；无主键表虚拟行标识切换；自定义提取器弹窗（基于 `copySql.ts`）。
- **实施顺序**：
  1. 在 `Driver` trait 新增 **`exec_checked_dml_batch(statements: &[CheckedStatement { sql, expected_rows: Option<u64> }])`**（在独立事务内 `COMMIT` 前逐句断言 `rows_affected == 1`，`== 0` 或 `> 1` 均立即 `ROLLBACK` 并返回 `DbError::ConcurrencyConflict`；单行带 `original_cells` 的编辑同样走事务，严禁 autocommit）；扩展 `dialect.rs:64` 支持 SQLite `_rowid_`（`WITHOUT ROWID` 拒写）与 Oracle `t.ROWID, t.*`（合法别名语法）。
  2. 注册 `db_analyze_query_editability` 与 `db_execute_conditional_update`（接入 `GuardedDriver` + `db_read_only_gate.rs` 表驱动追加行）于四层。
  3. 前端复用 `DataGrid.tsx::revertCell`、`src/components/dbviews/copySql.ts`、`TablePane.tsx` `rowKeys/keyColumn` 与 `useWriteGuard()`，新建 `gridPasteParser.ts`、`gridExtractors.ts`、`DataGridExtractorModal.tsx`、`VirtualRowIdPicker.tsx`、`DataGridSearchBar.tsx`、`EnumTemporalCellEditors.tsx`（并保留既有右键「设为空字符串」与「批量编辑选中单元格」）。
  4. 向 `src-tauri/tests/db_dml_roundtrip.rs` 新增不依赖 Docker 的 SQLite/DuckDB 并发冲突与虚拟行标识集成用例。
- **5 层验收用例**：
  - **L1**：`db::dml::tests`（`original_cells` 含 `NULL` / 浮点 / `BLOB`、复合主键 2+ 列、JOIN 基表拆分、条件更新参数化防注入）；`src/components/dbviews/gridPasteParser.test.ts` `[新建]`；`src/components/dbviews/gridExtractors.test.ts` `[新建]`。
  - **L2**：`DataGrid.safety.test.tsx` `[已有]` + `DataGrid.test.tsx` `[已有]`（`revertCell` + `⌘Z`、粘贴仅入草稿、`⌘F` 替换、`⌘S` 预览、只读触发顶层解锁不毁预览）。
  - **L3**：`db_dml_roundtrip` `[已有，新增 SQLite/DuckDB 用例]` + `db_sqlite` `[已有]` + `db_read_only_gate` `[已有]`：① `rows_affected == 0` 并发冲突整批回滚；② `rows_affected > 1` 强制回滚防误改多行；③ SQLite 无 PK 表 `rowid` 写回、`WITHOUT ROWID` 复合主键表；④ JOIN 查询按基表分组安全回写。
  - **L4**：`server_database_workflows.rs` `[已有]` 验证 `db_execute_conditional_update` Web 权限与只读拦截。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave1-grid` 验证脏格零左侧竖条、仅右上角 4px 点、三色点与查找条三主题无遮挡。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::dml db::write_ops
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_dml_roundtrip --test db_sqlite --test db_read_only_gate --test server_database_workflows
  npx vitest run src/components/dbviews/gridPasteParser.test.ts src/components/dbviews/gridExtractors.test.ts src/components/dbviews/DataGrid.test.tsx src/components/dbviews/DataGrid.safety.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave1-grid
  ```

#### `WU-06`：DataGrid 9 项选区统计、Filter/Sort 双向、外键内联预览、自动刷新与检查器/洞察升级
- **依赖**：`WU-05`（与 `WU-08` 并行；串行在 `WU-05` 后零 `DataGrid.tsx` 冲突；**`ResultInsights.tsx` 唯一归属本 WU**）
- **原型对齐锚点**：2 行工具栏（`eye` 下拉列显隐/隐藏相同列/隐藏空列/冻结首列/列布局持久化、自动刷新间隔拆分按钮 `关闭/5s/15s/30s`）；底栏条件浮现 9 项统计芯片 `#dg-metrics-pill`；外键单元格文字选中 vs 尾部 `↗` 预览卡 `#pop-fk`；右键「按此值筛选」；状态栏外链打开 `Hex/JSON`；右侧抽屉 `记录（保留上下行导航） \| 列查找 \| Hex / JSON`。
- **实施顺序**：
  1. 后端新增 `db_column_distinct_values`（**安全红线**：`where_clause` 必须先经 `pagination::read_query` 校验禁止 `;` 多语句/写关键字，上限 200 项）与 `db_fetch_fk_preview`（参数化查询单条被引用行）并完成四层注册。
  2. 前端基于现有 `gridSelection.ts`、`src/components/dbviews/gridFilter.ts`、`DatabaseRecordInspector.tsx`、`DatabaseValueInspector.tsx`、`ResultInsights.tsx`（单主色阶梯折线/柱状/饼图 + X/Y 多列），新建 `gridSelectionMetrics.ts`、`DataGridDistinctPopover.tsx`、`DataGridColumnFinder.tsx`、`DataGridHexViewer.tsx`、`DataGridJsonDiff.tsx`、`ForeignKeyPreviewPopover.tsx`、`columnFormatter.ts`。
- **5 层验收用例**：
  - **L1**：`db::dialect::tests`（`db_column_distinct_values` 注入拦截）；`src/components/dbviews/gridSelectionMetrics.test.ts` `[新建]`（9 项指标：负数/高精度小数/NULL/混合文本）；`src/components/dbviews/gridFilter.test.ts` `[已有]`（8 操作符 AND/OR 双向同步 + 方言转义）；`src/components/dbviews/columnFormatter.test.ts` `[新建]`。
  - **L2**：`DataGrid.test.tsx` `[已有]` + `DatabaseRecordInspector.test.tsx` `[已有]` + `DatabaseValueInspector.test.tsx` `[已有]` + `ResultInsights.test.tsx` `[已有]`：① 单格隐藏统计芯片、多格显示 9 项统计并复制；② 自动刷新在存在脏草稿/编辑态/请求中时自动暂停；③ 外键点文字不跳表、点 `↗` 弹预览；④ 记录抽屉上下行导航与 3 页签切换。
  - **L3**：`db_fk_identity` `[已有]` + `db_sqlite` `[已有]` 验证 `db_column_distinct_values`（含 NULL 桶、200 上限与注入拒绝）与复合外键 `db_fetch_fk_preview`。
  - **L4**：`server_db.rs` `[已有]` 验证两项查询命令属主鉴权。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave1-grid` 验证弹窗边界不超出视口、三主题对比度与单主色图表。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::dialect db::pagination
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_fk_identity --test db_sqlite --test server_db
  npx vitest run src/components/dbviews/gridSelectionMetrics.test.ts src/components/dbviews/gridFilter.test.ts src/components/dbviews/columnFormatter.test.ts src/components/dbviews/DatabaseRecordInspector.test.tsx src/components/dbviews/DatabaseValueInspector.test.tsx src/components/dbviews/ResultInsights.test.tsx src/components/dbviews/DataGrid.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave1-grid
  ```

#### `WU-07`：SQL 编辑器 Web Worker、5 模式运行菜单、DML 预检、多结果集与多库合并执行
- **依赖**：`WU-02`, `WU-04`（与 `WU-05` 并行；在 `WU-04` 之后修改 `result.rs`，确保多结果集内大值同样受控于 UI 出口大值外部化）
- **原型对齐锚点**：`#docpane-sql`（5 模式 `运行 ▾` 拆分按钮、保留既有 4 项的 `更多 ⋯` 菜单、`事务状态 ▾`、上下文栏切库同步 + 3 个带箭头 `<select>` + 最大化视图按钮、CodeMirror 双列 Gutter `▶` + `.param-tok` + 波浪 Quick Fix + 向上 Hover、输出栏 5 页签 `结果 1..N \| 洞察 \| 消息 \| 耗时 \| 执行计划` + `导出`）；`#modal-params`、`#modal-multidb`。
- **实施顺序**：
  1. 后端扩展 `QueryResult`（`result_sets`, `messages`, `timing`, `error_position`）适配 6 驱动；新建 `src-tauri/src/db/dml_preview.rs`（`db_preview_dml_changes` 仅支持单表安全重写，不可重写显式拒）与 `db_expand_wildcard` 并四层注册；在 UI 出口对 `result_sets` 同样应用 `externalize_large_values`。
  2. 前端将 Worker 拆为**纯分析内核 `sqlAnalysisCore.ts`** + `sqlAnalysis.worker.ts` + `sqlWorkerClient.ts`（带 `seq` 防乱序、`onerror` 降级重启、unmount `terminate()`）；新建 `sqlParameters.ts`（跳过字符串/注释/PG `::cast`）、`SqlParameterDialog.tsx`、`MultiDbExecuteDialog.tsx`（逐库走 `useWriteGuard()` + 按列名 UNION 合并与导出）、`QueryTimingPanel.tsx`；升级 `SqlEditor.tsx`、`SqlConsole.tsx`、`ExplainPlanViewer.tsx`（保留源 SQL/定位源 SQL + JSON/CSV/HTML/XLSX 导出）。
- **5 层验收用例**：
  - **L1**：`db::result::tests` + `db::dml_preview::tests`；`src/components/dbviews/sqlParameters.test.ts` `[新建]`；`src/components/dbviews/sqlAnalysisCore.test.ts` `[新建]`（500 KB 脚本分析耗时与准确性）；`src/components/dbviews/sqlWorkerClient.test.ts` `[新建]`（注入 Mock `Worker` 验证 `seq` 乱序丢弃、崩溃降级、`terminate()` 无泄漏，适配 jsdom）。
  - **L2**：`SqlConsole.test.tsx` + `SqlConsole.toolbar.test.tsx` + `SqlConsole.execution.test.tsx` + `SqlConsole.layout.test.tsx` + `SqlConsole.session.test.tsx` + `SqlEditor.diagnostics.test.tsx` + `ExplainPlanViewer.test.tsx` + `databaseWorkspace.styles.test.ts` + `DatabaseActionOwnership.test.tsx`（全部 `[已有]` 更新/回归）。
  - **L3**：`db_query_sessions`, `db_query_control`, `db_explain_formats`, `db_sqlite` `[已有]`（Tier 2 Docker PG/MySQL/MSSQL 验证多 `ResultSet`、NOTICE/Warnings、错误定位与 DML 预检零副作用）。
  - **L4**：`server_database_workflows.rs` `[已有]` 校验多库执行逐库验证属主与只读门禁。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave1-sql` 在真实 Chromium 中验证：① Vite 打包后的 module Worker 加载成功无 404/CSP 报错；② 3 个上下文 `<select>` 全带 `--select-arrow`；③ `运行 ▾` 箭头在默认/`:hover`/`[aria-expanded="true"]` 三态保持 `--accent-primary`/`--on-accent`；④ Hover 卡片首/末行均不裁切。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::result db::dml_preview
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_query_sessions --test db_query_control --test db_explain_formats --test db_sqlite --test server_database_workflows
  npx vitest run src/components/dbviews/sqlParameters.test.ts src/components/dbviews/sqlAnalysisCore.test.ts src/components/dbviews/sqlWorkerClient.test.ts src/components/dbviews/SqlConsole.test.tsx src/components/dbviews/SqlConsole.toolbar.test.tsx src/components/dbviews/SqlConsole.execution.test.tsx src/components/dbviews/SqlConsole.layout.test.tsx src/components/dbviews/SqlConsole.session.test.tsx src/components/dbviews/SqlEditor.diagnostics.test.tsx src/components/dbviews/ExplainPlanViewer.test.tsx src/components/workbench/databaseWorkspace.styles.test.ts src/components/dbviews/DatabaseActionOwnership.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave1-sql
  ```

#### `WU-08`：SQL 文件库、工作区持久化、统一 `⌘K`/`⌘⇧P`、双模全库搜、增强历史与 6 工具导入
- **依赖**：`WU-07`（与 `WU-06` 并行）
- **原型对齐锚点**：`SchemaBrowser` `对象树 \| SQL 库`（文件含连接/Schema 绑定副标题 + `+` 新建）+ 唯一 `⌘`（`⌘K`/`⌘⇧P` 双绑）；`DatabaseSearchModal` 双 Tab；`ImportConnectionsModal` 6 客户端 + 加密备份预览；`SettingsView` 接入「自动恢复上次工作区」；`HistoryPanel` 保留右侧侧栏并增过滤与回滚预览。
- **实施顺序**：
  1. 新建 `src-tauri/src/db/sql_library.rs`（基于已在 `Cargo.toml:59` 引入的 `cap-std` 严格沙箱化，Web 锁定 `<data_dir>/users/<actor.id>/sql_library`，Desktop 可选监听目录 `notify` 或有界轮询 via `OwnedWsEventSink`/`TauriSink` 推 `db://sql-file-changed`，Web 禁用 `db_sql_lib_watch_dir` 任意路径）与 `src-tauri/src/db/db_search.rs`（`db_search_data` + `db_search_structure`，支持 `db_cancel_metadata`）。
  2. 扩展 `src-tauri/src/db/history.rs`（`success`, `affected_rows`, `error`, `activity_kind`, `rollback_sql`）并四层同步注册。
  3. 前端升级 `DatabaseCommandPalette.tsx`（唯一面板，首项「新建连接」）、`ImportConnectionsModal.tsx` + `connectionImport.ts`（补 DataGrip / ARD Manager / RDM / SQLark 4 解析器，剥离全部密码/密文置 `needsAuth = true`，防畸形 XML/JSON 与 XXE，补加密备份勾选恢复）、`HistoryPanel.tsx`（回滚走 `useWriteGuard()`）、`SettingsView.tsx`（接入工作区自动恢复开关）、`SchemaBrowser.tsx`、`DbWorkbench.tsx`、`App.tsx`；新建 `SqlLibraryTree.tsx`、`DatabaseSearchModal.tsx`、`src/state/dbWorkspacePersistence.ts`（`⌘⇧T` + 退出防丢提示 + `userStore` 隔离）。
- **5 层验收用例**：
  - **L1**：`db::sql_library::tests`（`../etc/passwd`、软链逃逸拦截、目录卸载释放监听、全文检索）；`db::db_search::tests`；`db::history::tests`；`src/services/connectionImport.test.ts` `[已有]`（6 工具 fixture + 损坏 XML/JSON + 密码剥离 + 加密备份错密码失败）；`src/state/dbWorkspacePersistence.test.ts` `[新建]`（体积上限、`⌘⇧T`、`userStore` 隔离）。
  - **L2**：`DatabaseActionOwnership.test.tsx` `[已有]`、`DatabaseCommandPalette.test.tsx` `[已有]`、`ImportConnectionsModal.test.tsx` `[已有]`、`HistoryPanel.test.tsx` `[已有]`、`DbWorkbench.preview.test.tsx` `[已有]`、`src/state/tabPersistence.test.ts` `[已有]`、`src/state/history.test.ts` `[已有]`。
  - **L3**：`db_sqlite` `[已有]` 验证 `db_search_data`（数据命中 + 行预算 + 取消）与 `db_search_structure`。
  - **L4**：`server_isolation.rs` `[已有]`（`alice_and_bob`）验证 Web SQL 库按用户目录严格隔离、`db_sql_lib_watch_dir` 在 Web 端拒绝任意宿主路径、`OwnedWsEventSink` 隔离 `db://sql-file-changed`。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave1-workspace` 验证 `⌘K` 键盘导航与 ESC、SQL 库切换、6 工具导入弹窗三主题对齐。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::sql_library db::db_search db::history
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_sqlite --test server_isolation --test server_db
  npx vitest run src/services/connectionImport.test.ts src/state/dbWorkspacePersistence.test.ts src/state/tabPersistence.test.ts src/state/history.test.ts src/components/dbviews/DatabaseActionOwnership.test.tsx src/components/workbench/DatabaseCommandPalette.test.tsx src/components/modals/ImportConnectionsModal.test.tsx src/components/panels/HistoryPanel.test.tsx src/components/workbench/DbWorkbench.preview.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave1-workspace
  ```

---

### Wave 2（表结构设计器、Schema Diff、Data Compare 与企业级数据管道）

#### `WU-09`：原生真实 DDL 内省、扩展对象元数据、8 页签与 JDBC Sidecar 升级
- **依赖**：`WU-02`, `WU-03`, `WU-08`（Wave 2a 总前置节点，串行在 `WU-08` 后零 `SchemaBrowser.tsx` 冲突）
- **原型对齐锚点**：`TablePane` 单行 8 页签；`SchemaBrowser` 扩展对象节点 + 完整 Schema/表菜单（合并保留 ER/新建视图/重命名/删表等既有项）；对象源码页存储过程参数化执行。
- **实施顺序**：
  1. 后端扩展 `TableStructure`（`constraints`, `partitions`, `options`, 结构化 `indexes`）与 `Driver` trait（`table_ddl(schema, table, include_storage)` 标注 `source: "native" | "reconstructed"` + `list_extended_objects`）；新建 `src-tauri/src/db/native_ddl.rs`；扩展 `db_admin_sql.rs` 13 个管理命令全部挂接 `WU-02` 只读门禁（含 `db_vacuum_table`/`db_refresh_materialized_view`/`db_attach_database`/`ProcedureRun`）；**安全红线**：`db_attach_database` 在 Web Server 模式下仅允许 `:memory:` 或拒绝任意宿主文件路径（防挂载 `catio.db` 提权）。
  2. 升级 `src-tauri/jdbc-plugin`（`CatioJdbcPlugin.java` / `SessionRuntime.java` 增 `getTriggers` / `getConstraints` / `getTableDdl`）与 `CatioJdbcParityTest.java`；执行跨平台打包并同步提交非空 `src-tauri/resources/catio-jdbc-plugin.jar`：
     - macOS / Linux：`mvn -q -DskipTests -f src-tauri/jdbc-plugin/pom.xml package && cp src-tauri/jdbc-plugin/target/catio-jdbc-plugin.jar src-tauri/resources/catio-jdbc-plugin.jar`
     - Windows：`pwsh scripts/build-jdbc-plugin.ps1`
  3. 四层同步注册并更新 `SchemaBrowser.tsx`、`TablePane.tsx`（同步更新 `TablePane.test.tsx:50` 为 8 页签）、`ObjectPane.tsx`，新建 `ProcedureRunModal.tsx`、`ObjectDependenciesPanel.tsx`。
- **5 层验收用例**：
  - **L1**：`db::native_ddl::tests` + `db::db_admin_sql::tests`（标识符转义、`include_storage`、`DELETE` vs `TRUNCATE`）。
  - **L2**：`TablePane.test.tsx` `[已有]`（8 页签方向键/Home/End、能力门控、DDL 来源条）、`SchemaBrowser.menus.test.tsx` `[已有]`、`ObjectPane.test.tsx` `[已有]`、`DatabaseActionOwnership.test.tsx` `[已有]`。
  - **L3**：`mvn -f src-tauri/jdbc-plugin/pom.xml test package && cp src-tauri/jdbc-plugin/target/catio-jdbc-plugin.jar src-tauri/resources/catio-jdbc-plugin.jar`（全跑 3 个 Java 测试类并刷新 vendored JAR）；`CATIO_TEST_JDBC=1 CATIO_JDBC_PLUGIN_JAR="$PWD/src-tauri/resources/catio-jdbc-plugin.jar"` 跑 `db_jdbc_h2` + `db_jdbc_sessions`；SQLite + DuckDB 验证原生 DDL、Attach DB、依赖与统计；向 `db_read_only_gate.rs` 追加 13 管理写命令断言。
  - **L4**：`server_db.rs` `[已有]` + `server_isolation.rs` `[已有]` 验证管理命令属主鉴权 + Web 端 `db_attach_database` 拒绝打开 `catio.db` 或任意本机路径。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave2-meta` 验证 8 页签在 `1280×800` 与 `1440×900` 单行不换行不裁切。
- **退出门禁**：
  ```bash
  mvn -f src-tauri/jdbc-plugin/pom.xml test package && cp src-tauri/jdbc-plugin/target/catio-jdbc-plugin.jar src-tauri/resources/catio-jdbc-plugin.jar
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::native_ddl db::db_admin_sql
  CATIO_TEST_JDBC=1 CATIO_JDBC_PLUGIN_JAR="$PWD/src-tauri/resources/catio-jdbc-plugin.jar" cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_metadata_catalog --test db_sqlite --test db_duckdb --test db_jdbc_h2 --test db_jdbc_sessions --test db_read_only_gate --test server_db --test server_isolation
  npx vitest run src/components/workbench/TablePane.test.tsx src/components/workbench/SchemaBrowser.menus.test.tsx src/components/workbench/ObjectPane.test.tsx src/components/dbviews/DatabaseActionOwnership.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave2-meta
  ```

#### `WU-10`：多变更草稿表结构设计器、可视化新建表与 SQLite 事务外安全重建
- **依赖**：`WU-02`, `WU-09`（Wave 2b，与 `WU-11`, `WU-13` 并行）
- **原型对齐锚点**：`#tsec-struct` 与 `#struct-draft-bar`（6 结构子页签全留搜索/计数/刷新/行级删；统一草稿条；SQLite 重建按钮严格按 `capabilities.sqliteRebuild` 门控）；升级 `src/components/dbviews/CreateObjectModal.tsx`（注意真实目录在 `dbviews/`）支持新建表与分区表。
- **实施顺序**：
  1. 新建 `src-tauri/src/db/sql/table_alter.rs`（多方言建表/分区表/多变更 Alter SQL 生成）与 `src-tauri/src/db/sqlite_rebuild.rs`：**SQLite 协议铁律**——① 在独占物理连接锁上于**事务外**执行 `PRAGMA foreign_keys = OFF`（事务内是 NO-OP！）；② `BEGIN IMMEDIATE` → 建临时表 → `INSERT SELECT` → `DROP TABLE old`（严禁先 `RENAME old` 以免 SQLite 3.26+ 改写子表 FK！）→ `ALTER TABLE tmp RENAME TO old` → 重建索引与触发器；③ **执行查询 `PRAGMA foreign_key_check` 并读取结果集断言 0 行**（非空则 `ROLLBACK` 并返回详细违例行）；④ `COMMIT`；⑤ RAII Guard 在退出（含失败/panic）时于事务外无条件恢复 `PRAGMA foreign_keys` 原值。
  2. DDL 部署走独立 `fork_query_session()`（严禁走只允许 DML 的 `exec_batch`），MySQL/Oracle 标注 `transactional_ddl = false`；注册 `db_preview_create_table`, `db_apply_create_table`, `db_preview_table_alter`, `db_apply_table_alter`（重验 `expected_fingerprint` + `WU-02` 只读门禁）并追加至 `db_read_only_gate.rs`。
  3. 前端新建 `src/components/dbviews/structureDraft.ts`，升级 `StructureView.tsx` 与 `src/components/dbviews/CreateObjectModal.tsx`。
- **5 层验收用例**：
  - **L1**：`db::sql::table_alter::tests`（5 方言多变更/分区表）；`db::sqlite_rebuild::tests`；`src/components/dbviews/structureDraft.test.ts` `[新建]`。
  - **L2**：`StructureView.test.tsx` `[已有]` + `StructureView.workspace.test.tsx` `[已有]`（非 SQLite 绝对隐藏重建按钮、6 子页签搜索/计数/刷新/行级删保留、失败不称已回滚）。
  - **L3**：`db_sqlite` `[已有]` 扩展真实集成测试：① 重建**被子表外键引用的父表** + 索引 + 触发器 + 100 行数据，断言子表 FK 仍指原表名且 `PRAGMA foreign_key_check` 0 违例；② **自引用外键表**；③ `WITHOUT ROWID` / `STRICT` / 复合主键 / 生成列 / 依赖视图；④ 制造外键违例触发 `ROLLBACK` 后断言原表完整且 `PRAGMA foreign_keys` 已恢复为 `1`；⑤ `expected_fingerprint` 漂移拒绝执行。
  - **L4**：`server_database_workflows.rs` `[已有]` + `db_read_only_gate` `[已有]` 校验只读与隔离。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave2-struct` 验证三主题对齐与无竖条。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::sql::table_alter db::sqlite_rebuild
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_sqlite --test db_duckdb --test db_read_only_gate --test server_database_workflows
  npx vitest run src/components/dbviews/structureDraft.test.ts src/components/dbviews/StructureView.test.tsx src/components/dbviews/StructureView.workspace.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave2-struct
  ```

#### `WU-11`：Schema Diff（跨连接结构对比、双向交换、服务端缓存计划与回滚脚本）
- **依赖**：`WU-02`, `WU-09`（Wave 2b，与 `WU-10`, `WU-13` 并行）
- **原型对齐锚点**：`#docpane-diff`（3 步 Stepper + 双向交换 + 破坏性变更随勾选实时联动横幅 + 横向可滚词级并排 Diff + Step 3 `同步/回滚` 双页签与 `missingRollbackObjects` 不可逆告警条 + `<1280px` 协同 `effectiveCollapsed` 记忆折叠 Explorer）。
- **实施顺序**：
  1. 新建 `src-tauri/src/db/sql/schema_diff.rs`（拓扑依赖排序：**自引用外键 `A → A` 合法放行**，`A ↔ B` 互引用环显式报错；生成同步脚本 + 回滚脚本 + `missingRollbackObjects` + `impactReport`）与 `src-tauri/src/db/schema_diff_runner.rs`（CSPRNG `diff_id`/`plan_id` 绑定 `owner_id`；**防篡改红线**：`db_deploy_schema_sync(diff_id, plan_id, expected_target_fingerprint)` 从服务端缓存读取已审阅计划并实时重算目标库指纹，不信任客户端回传 SQL！DDL 经 `fork_query_session()` 执行）。
  2. 注册 `db_prepare_schema_diff`, `db_build_schema_sync_plan`, `db_deploy_schema_sync` 于四层，追加至 `db_read_only_gate.rs`。
  3. 前端新建 `SchemaDiffPane.tsx`、`SideBySideDdlDiff.tsx`、`src/state/schemaDiffConfigs.ts` 接入 `DbWorkbench.tsx` / `SchemaBrowser.tsx`。
- **5 层验收用例**：
  - **L1**：`db::sql::schema_diff::tests`（父子表/序列/视图拓扑排序、**自引用 FK 放行** vs 互引用环报错、双向交换对称性、异名映射、破坏性标记与 `missingRollbackObjects`）。
  - **L2**：`src/components/workbench/SchemaDiffPane.test.tsx` `[新建]` + `DbWorkbench.test.tsx` `[已有]`（勾选联动风险横幅、同步/回滚双页签、`<1280px` 协同 `effectiveCollapsed` 记忆折叠）。
  - **L3**：`db_sqlite` `[已有]` 闭环（对比 → 构建计划 → 部署 → 重比零差异 → 执行回滚脚本还原可逆对象 → 并发改目标库验证 `FingerprintMismatch` TOCTOU 拒绝）；Tier 2 Docker PG↔PG / MySQL↔MySQL 闭环。
  - **L4**：`server_isolation.rs` `[已有]`（`alice_and_bob`）校验 `source_conn_id`/`target_conn_id` 与 `diff_id`/`plan_id` 均归属当前用户。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave2-diff` 验证 `1280×800` / `1440×900` 下并排词级 Diff 在三主题下零截断、横向可滚。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::sql::schema_diff
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_sqlite --test db_read_only_gate --test server_isolation
  npx vitest run src/components/workbench/SchemaDiffPane.test.tsx src/components/workbench/DbWorkbench.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave2-diff
  ```

#### `WU-13`：统一作业任务中心（`OperationRegistry`）与独占快照流式导出
- **依赖**：`WU-02`, `WU-09`（Wave 2b，与 `WU-10`, `WU-11` 并行；是 `WU-12`/`WU-14`/`WU-15` 前置）
- **原型对齐锚点**：`src/components/shell/Sidebar.tsx::TitleBar` 主题按钮左侧条件显隐 `#btn-jobs` + `#pop-jobs`；`DataGrid` 轻量导出下拉 + 「高级导出…」打开 **3 步** `DatabaseExportDialog`（表与选项 → 确认 → 回执）。
- **实施顺序**：
  1. `src-tauri/Cargo.toml` 为 `zip` 增加公开纯 Rust 特性 `features = ["deflate"]`（注意：锁定的 `zip 2.4.2` 仅开 `deflate-flate2` 会因未启可选 `flate2` 报 `E0433`）。
  2. 新建 `src-tauri/src/db/task_history.rs`（`OperationRegistry`：128-bit CSPRNG `operation_id` 绑定 `owner_id` + `CancellationToken`；持久化任务历史按 `user_data_dir` 隔离且零凭据落盘）与 `src-tauri/src/db/streaming_export.rs`（经 `OwnedWsEventSink`/`TauriSink` 推 `db://task-progress`；**一致性快照必须经 `fork_query_session()` 在单一独占物理会话上开启 `REPEATABLE READ READ ONLY` / `WITH CONSISTENT SNAPSHOT` 并在 Drop/Cancel 时 `close_query_session()`**；支持原生 DDL、`zip_by_table`/`split_max_mb` Deflate ZIP、`bigint_as_text`、XLSX 超 `1,048,576` 行显式报错）。
  3. 注册 `db_task_history_list`, `db_task_cancel`, `db_start_export` 于四层；Web 端忽略客户端路径，写受控临时文件并经 `GET /api/db/export-download/:token`（Cookie + `owner_id` 双校验，下载或 TTL 后清理）流式下载。
  4. 前端新建 `src/components/dbviews/DataJobsPopover.tsx`、`src/state/dataJobs.ts`；升级 `src/components/shell/Sidebar.tsx`（`TitleBar`）、`src/App.tsx`、`DatabaseExportDialog.tsx`、`DataGrid.tsx`。
- **5 层验收用例**：
  - **L1**：`db::streaming_export::tests`（`CountingWriter` 断言边读边写且单次缓冲 `<= 4 MiB`、CSV RFC 4180、19 位 `BigInt` 写文本单元格、Deflate `split_max_mb` ZIP 解压还原、XLSX 超 `1,048,576` 行显式拒绝）；`db::task_history::tests`（零凭据落盘、取消留痕 `cancelled`）。
  - **L2**：`src/components/dbviews/DataJobsPopover.test.tsx` `[新建]`、`Sidebar.test.tsx` `[已有]`、`DatabaseExportDialog.test.tsx` `[已有]`、`DatabaseExportDialog.preferences.test.tsx` `[已有]`、`DataGrid.exportDraft.test.tsx` `[已有]`（空闲隐藏 `#btn-jobs`、运行显现、取消留痕、Web 文案「已发起下载」）。
  - **L3**：`db_sqlite` `[已有]` 100,000 行流式导出 + 计数期/写入期取消（`< 1s` 退出且临时目录 0 残留）；Tier 2 Docker PG 用 `generate_series(1, 200000)` 测一致性快照导出并发插入不受影响（100 万行全规模压测挂 `CATIO_TEST_EXPORT_1M=1`）。
  - **L4**：`server_database_workflows.rs` `[已有]` + `server_isolation.rs` `[已有]`（`alice_and_bob`）验证嵌套 `req.connId` 属主校验、`OwnedWsEventSink` 隔离 `db://task-progress`、`GET /api/db/export-download/:token` 跨用户返 `403/404` 及下载后清理。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave2-jobs` 通过 `routeWebSocket('/ws')` 实测空闲隐藏 → 推送 `running` 显现 `#btn-jobs` → 推送 `cancelled` 留痕 + 导出向导全部 `<select>` 箭头。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::task_history db::streaming_export
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_sqlite --test server_database_workflows --test server_isolation --test server_ws
  npx vitest run src/components/dbviews/DataJobsPopover.test.tsx src/components/shell/Sidebar.test.tsx src/components/dbviews/DatabaseExportDialog.test.tsx src/components/dbviews/DatabaseExportDialog.preferences.test.tsx src/components/dbviews/DataGrid.exportDraft.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave2-jobs
  ```

#### `WU-12`：批量多表流式 Data Compare 升级（含忽略列与截断安全熔断）
- **依赖**：`WU-02`, `WU-09`, `WU-13`（Wave 2c，与 `WU-14`, `WU-15` 并行；复用 `WU-13` `OperationRegistry` 与 `db_task_cancel`）
- **原型对齐锚点**：`#docpane-compare`（升级既有 `ComparePane.tsx`：左多表列表 + 保留连接/Schema 选择与 `CompareKeyPicker` + 源/目标交换 + 忽略列 + 真实截断横幅禁写 + 仅导出 SQL + 勾选同步预览；**严禁引入原型演示按钮 `#btn-cmp-trunc`**）。
- **实施顺序**：
  1. 新建 `src-tauri/src/db/data_compare.rs`：主键/唯一键游标分批比对、全局/单表忽略列（返 `unmatched_ignored_columns`）、保留 `binaryCells` 类型保真、接入 `WU-13` `OperationRegistry`（`operation_id` 取消 + `db://task-progress`）、CSPRNG `compare_id` 绑定 `owner_id`、**硬熔断**：`source_truncated || target_truncated` 时强制 `sync_eligible = false` 且后端拒绝生成/执行任何写 SQL。
  2. 注册 `db_data_compare_batch`, `db_build_data_compare_sync_sql`, `db_apply_data_compare_sync` 于四层并追加至 `db_read_only_gate.rs`。
  3. 升级 `ComparePane.tsx` / `compareTables.ts` / `compareKeys.ts`（消费 `WU-09` 结构化唯一索引元数据，拒绝部分索引与含 nullable 列索引），新建 `CompareFieldMappingModal.tsx`、`src/state/dataCompareConfigs.ts`。
- **5 层验收用例**：
  - **L1**：`db::data_compare::tests`（忽略列与未匹配告警、二进制 vs `0xdeadbeef` 文本零混淆、截断态调 `build_sync_sql`/`apply_sync` 返 `DbError::SyncRefusedTruncated`）；`compareKeys.test.ts` `[已有]`（部分/nullable 唯一索引拒写）。
  - **L2**：`ComparePane.test.tsx` `[已有]`、`compareTables.test.ts` `[已有]`、`compareTables.binary.test.ts` `[已有]`、`compareSelection.test.ts` `[已有]`（截断横幅禁用同步、多表勾选隔离、无演示开关按钮）。
  - **L3**：`db_sqlite` `[已有]` 构造 5 表 × 20,000 行（`row_budget=25_000` 全量同步重比零差异 + `row_budget=5_000` 触发截断硬拒绝）+ 中途取消释放游标。
  - **L4**：`server_isolation.rs` `[已有]`（`alice_and_bob`）校验嵌套 `req.sourceConnId`/`req.targetConnId`、`compare_id` 与 `operation_id` 归属。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave2-compare` 验证三主题对齐。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::data_compare
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_sqlite --test db_read_only_gate --test server_isolation
  npx vitest run src/components/workbench/ComparePane.test.tsx src/components/workbench/compareKeys.test.ts src/components/workbench/compareTables.test.ts src/components/workbench/compareTables.binary.test.ts src/components/workbench/compareSelection.test.ts
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave2-compare
  ```

#### `WU-14`：多编码 / 新建表自动推断流式导入与 SQL 文件批量执行增强
- **依赖**：`WU-02`, `WU-13`（Wave 2c，与 `WU-12`, `WU-15` 并行）
- **原型对齐锚点**：升级 `TableImportDialog.tsx`（**严格保持 4 步**：文件预览 → 列映射与模式 [已有表/新建表推断] → 确认操作 [`REPLACE` 强制重输表名] → 执行回执 [导出失败行、无二次执行按钮]）与 `SqlFileDialog.tsx`。
- **实施顺序**：
  1. `src-tauri/Cargo.toml` 新增 `encoding_rs = "0.8"`，并将 `bytes = "1"` 移入 `[dependencies]`；在 `Driver` trait 增加 `bulk_import` / `copy_in` 方法并由 `ManagedDriver` / `GuardedDriver` 透传。
  2. 升级 `table_import.rs` / `write_ops.rs`：多编码流式解码（处理多字节字符跨 64 KiB chunk 边界）、Excel Sheet 与起止行、前 100 行推断 DDL、`conflict_strategy`、`continue_on_error`（PG 必须使用 `SAVEPOINT` + `ROLLBACK TO SAVEPOINT` 防止 `25P02` 事务中止雪崩；上限 1,000 条错误行导出 CSV）、SHA-256 预览指纹校验、PG `COPY FROM STDIN`、接入 `WU-02` 只读门禁与 `WU-13` `operation_id` 取消。
  3. 升级 `sql_file.rs` / `sql_file_io.rs` / `server_sql_file.rs`：Desktop 端 `SOURCE`/`\i` 经 `canonicalize()` 限制在基准目录内并拦截 `../`、Windows `..\`/盘符/UNC、软链逃逸与深度 > 8 循环引用；**Web 端 `server_sql_file.rs` 强制 `allow_includes: false` 彻底禁用 `SOURCE`/`\i`（防读 `/tmp` 跨用户临时文件）**；Web 端多文件/单表恢复/失败日志走受控 `*_bytes`（明文维持 8 MiB 限制或复用 `/api/sftp/upload` 同款 multipart 路由）与 `downloadToken`。
  4. 升级 `TableImportDialog.tsx`、`ImportParsingOptions.tsx`、`SqlFileDialog.tsx`。
- **5 层验收用例**：
  - **L1**：`db::table_import::tests`（GB18030 4 字节汉字跨 64 KiB chunk 边界、UTF-16LE BOM、前 100 行类型推断、`continue_on_error` 1,000 条封顶、指纹不匹配拒绝）；`db::sql_file::tests`（相对 `\i` 展开、`../`/`..\`/UNC/软链逃逸/循环 `a→b→a` 拒绝、`allow_includes=false` 拒绝、Dump 单表提取）。
  - **L2**：`TableImportDialog.test.tsx` `[已有]`、`TableImportDialog.options.test.tsx` `[已有]`、`SqlFileDialog.test.tsx` `[已有]`、`DatabaseFileFlows.test.tsx` `[已有]`、`db.importOptions.test.ts` `[已有]`、`db.sqlFile.test.ts` `[已有]`（验证 **4 步**完整流程含列映射、`REPLACE` 重输表名、回执页无重复执行按钮）。
  - **L3**：`db_import_options`, `db_sql_file_execution`, `db_sqlite`, `db_read_only_gate` `[已有]`（Tier 2 Docker PG 验证 `COPY` 50,000 行导入 + `SAVEPOINT` `continue_on_error` 无 `25P02` 雪崩）。
  - **L4**：`server_sql_file.rs` `[已有]` + `server_database_workflows.rs` `[已有]` 校验 Web 端彻底拒绝 `\i`/`SOURCE`、拒绝超 8 MiB 或非法 Base64、拒绝服务端路径探测。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave2-io` 验证 4 步导入向导与全部 `<select>` 箭头（三主题）。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::table_import db::sql_file
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_import_options --test db_sql_file_execution --test db_sqlite --test db_read_only_gate --test server_sql_file --test server_database_workflows
  npx vitest run src/components/dbviews/TableImportDialog.test.tsx src/components/dbviews/TableImportDialog.options.test.tsx src/components/dbviews/SqlFileDialog.test.tsx src/components/dbviews/DatabaseFileFlows.test.tsx src/services/db.importOptions.test.ts src/services/db.sqlFile.test.ts
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave2-io
  ```

#### `WU-15`：多对象结构 + 数据跨库迁移（`TransferPane`）与结果集直传目标表
- **依赖**：`WU-02`, `WU-07`, `WU-09`, `WU-13`（Wave 2c，与 `WU-12`, `WU-14` 并行）
- **原型对齐锚点**：`#docpane-transfer`（`DbWorkbench` 文档标签页 `kind: 'transfer'`：左任务树 + 右 3 步向导、每表 `WHERE` 弹窗、大小写 `<select>`、`需复核` DDL 弹窗、Step 2→3 覆盖模式重输目标名门禁、接入 `#pop-jobs`）；`SqlConsole` 输出栏「传至目标表」打开 `QueryResultTransferModal`。
- **实施顺序**：
  1. 新建 `src-tauri/src/db/transfer_structure_plan.rs`（拓扑依赖排序含自引用 FK 放行、跨引擎类型映射、大小写转换重名碰撞 preflight 报错、**每表 `WHERE` 强制经 `pagination::read_query` 防注入校验**、视图 DDL `needsReview` 标注）与 `src-tauri/src/db/transfer_runner.rs`（CSPRNG `plan_id` 绑定 `owner_id`、同实例 `INSERT INTO ... SELECT`、跨引擎流式批写、执行前重算 `targetFingerprint`、DDL 经 `fork_query_session()` 执行、接入 `WU-02` 只读门禁与 `WU-13` `operation_id`）。
  2. 注册 `db_plan_transfer`, `db_start_transfer`, `db_transfer_query_result` 于四层并追加至 `db_read_only_gate.rs`。
  3. 前端更新 `DbWorkbench.tsx`（新增 `kind: 'transfer'`）与 `SqlConsole.tsx`（接「传至目标表」），新建 `TransferPane.tsx`、`TransferTaskTree.tsx`、`QueryResultTransferModal.tsx`、`src/state/transferTasks.ts`（仅存 profileId/对象/映射，零凭据）；将旧 `DataTransferDialog.tsx` 转为打开 `TransferPane` 的薄封装或迁完测试后清理，禁止双入口并存。
- **5 层验收用例**：
  - **L1**：`db::transfer_structure_plan::tests`（类型映射、**大小写重名碰撞报错**、每表 `WHERE` 注入拒绝、自引用 FK 与父子表拓扑排序）；`src/state/transferTasks.test.ts` `[新建]`（零凭据落盘）。
  - **L2**：`src/components/workbench/TransferPane.test.tsx` `[新建]` + `DbWorkbench.test.tsx` `[已有]` + `SqlConsole.test.tsx` `[已有]`（3 步切换保留每表 `WHERE`、点击 `需复核` 审阅 DDL、覆盖重输目标名、只读触发顶层解锁、「传至目标表」预填列结构）。
  - **L3**：`db_sqlite` + `db_duckdb` `[已有]` 完成 SQLite→DuckDB 端到端多表迁移（含外键、索引、二进制、每表 `WHERE`、大小写转换、`FingerprintMismatch` 漂移拒绝、中途取消留痕 `已取消`）；Tier 2 Docker 完成 PG↔MySQL、SQLite→PG 端到端迁移。
  - **L4**：`server_isolation.rs` `[已有]`（`alice_and_bob`）校验嵌套 `req.sourceConnId`/`req.targetConnId`、`plan_id` 与 `operation_id` 归属及 Web 只读拦截。
  - **L5**：`node scripts/verify-db-ui.mjs --suite=wave2-transfer` 验证 `#docpane-transfer` 3 步视图、任务树、大小写 `<select>` 箭头、作业进度联动（三主题）。
- **退出门禁**：
  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- db::transfer_structure_plan db::transfer_runner
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test db_sqlite --test db_duckdb --test db_read_only_gate --test server_isolation
  npx vitest run src/state/transferTasks.test.ts src/components/workbench/TransferPane.test.tsx src/components/workbench/DbWorkbench.test.tsx src/components/dbviews/SqlConsole.test.tsx
  npx tsc --noEmit && npm run build && node scripts/verify-db-ui.mjs --suite=wave2-transfer
  ```

---

## 3. 分层测试底座与自动化验收流水线（Agent Harness）

### 3.1 四级执行流水线（按 Wave 累积解锁，杜绝循环死锁与静默假绿）

| 级别 | 触发时机 | 外部依赖 | 强制执行的精确命令 |
|---|---|---|---|
| **Tier 0（内循环）** | 每次代码编辑后 | 无 | `npx tsc --noEmit`；targeted `npx vitest run <file>`；`cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib -- <mod>` |
| **Tier 1（单 WU 退出门禁）** | 任一 `WU-xx` Commit 前 | 仅本地进程 + JDK 17（JDBC 用例） | 本 WU 退出门禁全部命令 + **截至当前 WU 依赖闭包已存在的**核心免 Docker 目标（`WU-03` 起含 `tests/i18n.test.ts`, `tests/icon.test.tsx`, `server_db`；`WU-01` 起追加 `db_transport_tunnel`, `server_isolation`；`WU-02` 起追加 `db_read_only_gate`, `server_mcp`, `server_ws` 及带 env 的 `db_jdbc_h2`）+ `node scripts/verify-db-ui.mjs --suite=<当前WU所属suite>` |
| **Tier 2（Wave 合入门禁）** | Wave 0 / Wave 1 / Wave 2 并行分支合入后 | Docker Database Lab（`tests/database-lab/compose.yml`） | 启动 8 引擎 Docker 容器并导出 `CATIO_TEST_*`（+ `CATIO_TEST_JDBC=1 CATIO_JDBC_PLUGIN_JAR="$PWD/src-tauri/resources/catio-jdbc-plugin.jar"`）→ 运行同步更新后的全矩阵目标（与 `tests/database-lab/run.ps1` 单一真相源一致：`db_postgres`, `db_mysql`, `db_sqlserver`, `db_clickhouse`, `db_mongo`, `db_redis`, `db_elasticsearch`, `db_rqlite`, `db_sqlite`, `db_duckdb`, `db_jdbc_h2`, `db_jdbc_sessions`, `db_dml_roundtrip`, `db_import_options`, `db_typed_values`, `db_binary_engines`, `db_fk_identity`, `db_explain_formats`, `db_metadata_catalog`, `db_sql_file_execution`, `db_sql_stream`, `db_query_sessions`, `db_query_control`, `db_http_parity`, `db_duckdb_transaction_regression`, `db_parity`, `db_extended_parity`, `db_transport_tunnel`, `db_read_only_gate`, `server_db`, `server_database_workflows`, `server_sql_file`, `server_tunnel`, `server_isolation`, `server_mcp`, `server_ws`）+ 复用 `src-tauri/examples/database_lab_server.rs` 跑真实 SQLite `:memory:` 浏览器烟雾 |
| **Tier 3（Phase 0–2 结项签发）** | `WU-15` 合并且 Tier 2 全绿后 | 全量构建 + Docker Lab + Playwright | ① `npx tsc --noEmit && npm run build && npm run test`；<br>② 双头独立编译检查（必须带 `--no-default-features`）：<br>`cargo check --manifest-path src-tauri/Cargo.toml --no-default-features --features desktop`<br>`cargo check --manifest-path src-tauri/Cargo.toml --no-default-features --features server --bin catio-server`；<br>③ `mvn -f src-tauri/jdbc-plugin/pom.xml test`（覆盖全部 3 个 Java 测试类）并校验 `src-tauri/resources/catio-jdbc-plugin.jar` 非空；<br>④ `node scripts/verify-db-ui.mjs --suite=all`（Dawn/Amber/Grove × `1440×900` & `1280×800`）；<br>⑤ Catio 非数据库宿主全回归：`cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --test ssh_conn --test ssh_term --test ssh_manager --test ssh_tunnel --test ssh_proxyjump --test sftp_backend --test sftp_transfer --test server_sftp --test server_tunnel --test server_ws --test server_auth --test server_secrets --test server_mcp --test agent_runtime --test automation_builtin_skills` |

### 3.2 四套核心自动化验收夹具规格（全部明确归属 WU）

1. **`scripts/verify-db-ui.mjs`（随 `WU-03` 创建，支持 `--mode=server|desktop` 与 `--suite=...` 渐进解锁）**：
   - **双模式确定性纯浏览器驱动**（自动拉起 `vite preview --port 0` 动态端口防 worktree 冲突；支持 `CATIO_PLAYWRIGHT_EXECUTABLE` 或回退链 `[chrome, msedge, chromium]`）：
     - `--mode=server`（默认）：`page.addInitScript(() => { window.__CATIO_SERVER__ = true })` + `page.route('**/api/invoke', ...)` 完整拦截 `auth_me`、全部 10 个 `USER_STORES` 的 `store_list`（含 `db-connections`/`connections`/`groups` 注入 PROD PG + MySQL + SQLite `:memory:` + SSH Bastion，严守 §4 Web 零宿主路径红线）、`store_set` 及全部 `db_*` RPC（返回完整 `capabilities`、`readOnly: true`、双 schema `['public','reporting']`、`LargeValueRef`/FK 数据）+ `page.routeWebSocket('**/ws', ...)` 主动推送 `db://task-progress`（`running` → `cancelled`）与 `db://connection-liveness`。
     - `--mode=desktop`：`page.addInitScript` 注入 `window.__TAURI_INTERNALS__` mock `invoke`，覆盖 Desktop 专属 UI（主机 7 协议含 `RDP/Local/Serial`、SSH `key_path`/`ProxyCommand`、mTLS 证书路径、`custom_jdbc`、本地 SQLite 文件选择）。
   - **10 项机器硬断言**（按 `--suite` 分波次启用，且断言 #2/#4/#5/#6/#7 均强制 **`matched.length > 0` 非空命中守卫**，匹配 0 节点即直接 fail，杜绝选择器漂移静默假绿）：
     1. `console.error` 与 `pageerror` 严格为 `0`。
     2. 所有可见 `<select>`（`matched.length > 0`）的 `getComputedStyle(el).backgroundImage` 包含 `data:image/svg+xml`。
     3. `document.querySelectorAll('svg[data-icon-fallback="true"]').length === 0`。
     4. 受限选择器（`[data-testid="conn-row"]`, `[data-testid="grid-row"] > *`, `[data-testid="db-toast"]`，要求对应视图 `matched.length > 0`）既无 `border-left-width >= 2px` 非透明边，也无 `::before` 伪元素彩色竖条。
     5. 暗色主题下 `.connection-logo` / `.engine-glyph`（`matched.length > 0`）计算背景非透明且非冷白 `#F8FAFC`。
     6. 所有可见 `input[type="checkbox"]`（对应视图 `matched.length > 0`）满足 `appearance === 'none'`。
     7. 暗色主题下打开模态的遮罩背景（`matched.length > 0`）计算亮度 `luminance < 0.15`（杜绝 `color-mix(--cta-bg)` 发白灰雾）。
     8. `SqlConsole` `运行 ▾` 箭头（`WU-07+`）在默认、真实 `:hover` 与 `[aria-expanded="true"]` 三态保持 `--accent-primary`/`--on-accent`；Vite 打包的 SQL Web Worker 无 404/CSP 报错。
     9. `TitleBar`（`WU-13+`）空闲不含搜索框与 `#btn-jobs`；`/ws` 推 `running` 作业后 `#btn-jobs` 显现；推 `cancelled` 后弹窗留痕 `已取消`。
     10. `1440×900` & `1280×800` 下 `scrollWidth <= innerWidth`、关键弹窗/下拉框 `getBoundingClientRect()` 在视口内零裁切、新增区域正文 WCAG 2.1 对比度 `>= 4.5:1`。
2. **`src-tauri/tests/db_transport_tunnel.rs`（随 `WU-01` 创建）**：
   - 复用 `common::test_server::start_forwarding().await` 与临时 `known_hosts_dir`，零外部 `sshd` 依赖验证 TOFU 拦截、隧道转发、TLS SNI 保留、会话复用与 `Drop` 端口释放。
3. **`src-tauri/tests/db_read_only_gate.rs`（随 `WU-02` 创建，后续写 WU 持续追加表行）**：
   - 表格驱动覆盖 Desktop Core + Web `/api/invoke` 全部写命令 + MCP `tool_query_sql`/`tool_write_sql`/`tool_insert_rows` + 非 SQL 引擎写命令，断言 `DbError::ReadOnlyBlocked` → `db_unlock_writes` → 过期自动重锁 → 同库双 `connId` 互不串扰 → 断连即撤销。
4. **`tests/i18n.test.ts` 增强（随 `WU-03` 更新）**：
   - 递归比对 `src/i18n/zh.json` 与 `src/i18n/en.json`：① 叶子 key 对称差集为空；② 同路径节点类型一致（防一侧 string 一侧 object）；③ `{{var}}` 插值变量集合双语完全一致；④ 无空字符串及 `TODO` 占位。

---

## 4. 跨切面安全、数据完整性、性能边界与零回归红线清单

以下 5 类红线任意一条违例即判定 **`P0` 硬阻断**：

| 领域 | 机器可检红线 | 对应验证手段 |
|---|---|---|
| **凭据与安全卫生** | 密码、SSH passphrase、代理密码、Client Key、解锁 token 绝不出现在 `DbProfile`、`localStorage`、`task_history`、`history.rs`、`transferTasks`、`Debug` 字符串或日志中；`save_password=false` 不写 Keychain；6 工具导入强制剥离密文并置 `needsAuth=true` | Rust `format!("{:?}", cfg)` 负向断言；Vitest 扫 `localStorage`；`connectionImport.test.ts`；`server_secrets.rs` |
| **Web Server 零本机路径、RCE 防护与双用户隔离** | 全部新命令校验顶层与嵌套 `req.*ConnId` 及 CSPRNG 句柄 `owner_id`；`OwnedWsEventSink` 隔离全部 `db://` 推送；Web 禁用 `proxy_command`/`key_path`/`*_cert_path`/`custom_jdbc_jars·url`/`db_attach_database` 任意路径/`SOURCE`·`\i`/宿主 `sqlite`·`duckdb`（防读写 `catio.db` 提权）；拒绝蹭连他人回环隧道端口；SQL 库用 `cap-std` 锁定用户目录 | `server_isolation.rs`（`alice_and_bob` 双非 admin 双向越权）；`server_ws.rs`；`server_sql_file.rs`；`sql_library::tests` |
| **数据完整性与写防呆** | ① `GuardedDriver` + 命令级双层只读门禁覆盖 Desktop/Web/MCP/非 SQL；② 乐观锁在事务内逐句验 `rows_affected == 1`（0 或 >1 均回滚）；③ Data Compare 截断 `sync_eligible=false` 后端硬拒写；④ `REPLACE` 强制精准重输表名 + SHA-256 指纹；⑤ Schema Diff/Transfer 部署从服务端 `plan_id` 读取并实时重算目标指纹；⑥ `write_timeout_secs` 返回 `WriteTimeoutUnknownOutcome` 不宣称回滚不重试；⑦ SQLite 重建事务外关 FK + 读取 `PRAGMA foreign_key_check` 0 行 + RAII 恢复；⑧ 大值截断仅限 UI 出口，不损导出/迁移/比对；⑨ PG `continue_on_error` 走 `SAVEPOINT` 防 `25P02`；⑩ `WHERE` 过滤经 `pagination::read_query` 防注入 | `db_read_only_gate.rs`、`db_dml_roundtrip.rs`、`data_compare::tests`、`sqlite_rebuild::tests`、`table_import::tests`、`db_binary_engines.rs` |
| **性能与资源上限** | ① DataGrid 10,000 行 `[data-testid="grid-row"]` 挂载 `> 0 && < 120`；② `>64 KiB` 单元格走 `LargeValueStore` 有界 LRU、断连释放；③ 500 KB SQL 在 Web Worker 执行不阻塞主线程；④ 流式导出单次缓冲 `<= 4 MiB`、取消 `< 1s` 退出且 0 临时残留（XLSX 超 `1,048,576` 行显式拒）；⑤ 手动事务独立 `tx_started_at` 300s 自动 `ROLLBACK` | `gridVirtualizer.test.ts`、`DataGrid.test.tsx`、`db::large_value::tests`、`sqlAnalysisCore.test.ts`、`CountingWriter` 单测、Tier 2 大表测试 |
| **Catio 宿主能力零破坏** | SSH/Mosh/Telnet/Serial/VNC/RDP/Local、SFTP、端口隧道、MCP 与 25 内置 Skill、Agent 运行时、自动扫描、Server 认证与隔离全部零回归；§0.2B 既有数据库能力零误删 | Tier 3 非 DB 回归全集 + 全量 `npm run test` |

---

## 5. 缺陷分级、阻断门禁与机器可核验交付回执

### 5.1 缺陷分级与准入规则

- **`P0`（硬阻断，严禁 Commit / Merge）**：只读保护绕过（含 MCP/Web/非 SQL）、数据静默截断/损坏/误删、凭据落盘或泄漏、Web Server RCE/路径穿越/跨用户越权/WS 广播泄露、编译/类型/单测/集成测试失败、Java 改动未同步 `catio-jdbc-plugin.jar`、宿主能力回归或误删 §0.2B 既有能力。
- **`P1`（当前 WU 门禁不通过）**：四层注册不全、缺失 `zh/en` i18n 键或 `{{var}}` 不一致、`<select>` 缺向下箭头、`data-icon-fallback="true"` 非 0、出现被禁彩色竖条、三主题硬编码色或对比度 `< 4.5:1`、违背 §0.2 `ACTION-MAP` 归属、L1–L4 正文用例未跑在退出门禁中。
- **`P2`（所在 Wave 合并前清零）**：微间距微调、次级空态文案与非关键动画打磨。

### 5.2 强制 Agent 交付回执模板（`schema_version: 2`，供 Orchestrator 机器校验并自动解锁下游 WU）

```yaml
schema_version: 2
wu_id: WU-XX
verdict: PASS # PASS | BLOCKED | NEEDS_FIX
branch: agent/wu-xx
base_commit: <upstream-merged-sha>
commit: <wu-commit-sha>
depends_on_verified:
  - { wu: WU-YY, commit: <sha>, is_ancestor: true }
hot_files_touched: [<paths from §0.3C>]
red_tests_added:
  - <path>::<test_name>
commands_registered:
  - name: <db_command_name>
    tauri_cmd: true
    lib_rs: true
    server_rs: true
    ts_wrapper: true
    read_only_gate: true | n/a
    owner_and_nested_req_gate: true | n/a
events_registered:
  - topic: <db://...>
    uses_owned_ws_event_sink: true
jdbc_jar_updated: true | false | n/a
gates_executed:
  - tier: 1
    cmd: "<exact command>"
    exit_code: 0
    passed: 42
    failed: 0
    skipped: 0
env_skips:
  - { target: db_postgres, env_var: CATIO_TEST_PG_URL, deferred_to_tier: 2 }
visual_check:
  status: passed # passed | n/a
  cmd: "node scripts/verify-db-ui.mjs --suite=..."
  exit_code: 0
  viewports: ["1440x900", "1280x800"]
  themes: [dawn, amber, grove]
  console_errors: 0
  select_arrows_missing: 0
  fallback_icons: 0
  left_stripes: 0
  wcag_contrast_failures: 0
```
