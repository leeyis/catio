# Catio vs DBX（最新上游）数据库功能全景 GAP 分析与 Phase 0–2 实施蓝图

> **文档状态**：已确认目标边界与阶段优先级（2026-12-12 定稿）
>
> **源码核对基线**：
> - **Catio**：本地 `main` 分支 `96b7fbd`（2026-12-12）
> - **DBX 上游**：`https://github.com/t8y2/dbx` 默认分支 `main` 最新提交 `8ba21ed6bdca411355993c0f86ccbfd3c5fe2b92`（2026-12-12 11:36 +08:00，对应 `v0.6.79+`，PR `#16590+`）
>
> **前序文档与配套交付**：
> - 仓库原有 `docs/dbx-current-gap-review.md` 与 `docs/dbx-upstream-baseline.md` 停留在 2026-10-07 的 DBX `d69faca`。本文档基于 2026-12-12 最新双边代码重新完成全量源码核对，并结合已拍板的产品边界，作为后续“数据库功能全面对齐 DBX”的总纲文档。
> - **面向 AI Agent 的可执行工程蓝图（无人类工期估算，按 DAG 原子 Work Unit 编排）**：[docs/superpowers/plans/2026-12-12-dbx-phase0-2-agent-blueprint.md](./superpowers/plans/2026-12-12-dbx-phase0-2-agent-blueprint.md)
> - **高保真 HTML 交互式融合原型（Dawn / Amber / Grove 三主题，严格融合 Catio 现有外壳与 ACTION-MAP）**：[docs/prototypes/dbx-parity-phase0-2.html](./prototypes/dbx-parity-phase0-2.html)

---

## 1. 目标边界与已确认决策（Scope & Non-Goals）

在启动对齐工程前，以下 4 项战略决策已明确冻结，后续所有设计、排期与实施必须严格遵守：

| 决策项 | 结论 | 执行约束 |
|---|---|---|
| **1. 中间件与配置中心** | **明确排除（Non-Goal）** | 不纳入 Kafka / RocketMQ / RabbitMQ / Pulsar / MQTT 及 Nacos / Consul / ZooKeeper / etcd（对应 DBX 中 10 个非数据库 Profile 与 ~250 个中间件命令）。聚焦**纯数据库全家族**。 |
| **2. 第三方插件市场与 SDK** | **不复刻，资源集中** | 不建设 DBX 式第三方签名沙箱插件商店与 Go/Rust/TS 插件 SDK；将研发资源集中在**纯数据库核心能力**与**模块化 Driver Agent（Java + Go 专精驱动 + 驱动商店）**。 |
| **3. 当前主攻优先级** | **集中攻克 Phase 0–2** | 先全面打穿 **Phase 0（传输层/安全护栏/架构筑基）→ Phase 1（SQL 编辑器/文件库/DataGrid/工作区）→ Phase 2（表结构设计器/原生 DDL/Schema Diff/Data Compare/流式导入导出与多对象迁移）**。Phase 3–5 作为明确后续阶段，不打断当前主线。 |
| **4. 宿主优势保护** | **保留 Catio 一体化架构** | 不为“长得像 DBX”重写 Catio 外壳。保留 SSH / SFTP / VNC / RDP 融合工作台、多用户 Web Server 模式、资产自动扫描、以及内置 25 个运维/数据库 Skill 与自动化调度引擎。 |

---

## 2. 全局量化对照与架构代差

### 2.1 纯数据库口径核心指标对比

> 以下已按决策 #1 剔除 DBX 的 10 个中间件/配置中心 Profile 与中间件专属命令，仅对标纯数据库能力。

| 维度 | 当前 Catio (`96b7fbd`) | 最新 DBX (`8ba21ed6`, 纯数据库口径) | 差距判断 |
|---|---|---|---|
| **纯数据库引擎 Profiles** | **57 个**（`src/services/dbEngines.ts`） | **102 个**（`catalog.yaml` 112 个减去 10 个 MQ/配置中心） | 净缺 **44–45 个**引擎/变体（重点在向量/图/边缘云原生/时序/检索/部分信创与大数据） |
| **原生 Rust 协议驱动** | **10 个**（PG/MySQL/SQLite/DuckDB/MSSQL/CH/rqlite/ES/Mongo/Redis） | **25+ 个原生实现**（6 个独立驱动 crate + D1/Turso/CouchDB/DynamoDB/Meilisearch/Solr/HBase/Vector/InfluxDB/VictoriaMetrics/Salesforce 等） | 原生协议覆盖与单引擎深度存在明显差距 |
| **扩展驱动架构** | **1 个通用 Java JDBC Sidecar**（`CatioJdbcPlugin.java`，1,531 LOC，覆盖 27 个 JDBC profile） | **55 个专精 Java/Go Driver Agent**（含 Oracle Go/OCI、Kingbase/Vastbase/Cassandra/Neo4j/Nebula/Hive/Argo Go 等）+ 驱动商店/JRE/离线包管理 | **架构级代差**：单一通用 JDBC 无法支撑 Oracle/达梦/DB2/虚谷等深度对象、触发器、真实 DDL 与调试 |
| **SQL 方言与语义底座** | 前端手写方言表 + 主线程轻量 CST + Rust 局部规则 | **37 个声明式 YAML 方言** + 4 个独立 SQL Crate（`dbx-sql-{core,data,dialect,schema}`）+ Web Worker 分析管线 | 跨模块方言一致性、DDL 生成完整度与大脚本文档性能差距大 |
| **数据库 Tauri 命令数** | **56 个**（`src-tauri/src/db/commands.rs`） | **~550+ 纯数据库命令**（总 822 命令 + 70 独立 Schema 命令，扣除非数据库/中间件/插件后） | 功能覆盖深度约在 DBX 纯数据库能力的 **25%–32%** 区间 |
| **MCP 数据库工具数** | **9 个**（库/表/DDL/基础 CRUD） | **30+ 纯数据库 MCP 工具**（总 54 个含中间件；数据库侧含显式会话事务、EXPLAIN、Schema 检索、Redis、UI 联动打开表/展示结果、三档细粒度授权与审批） | 缺事务会话、计划、非关系型工具、三档细粒度权限与 UI 联动 |
| **历史遗留状态纠偏** | `docs/dbx-current-gap-review.md` 记录的部分未提交草稿（可固定列查找侧栏、执行计划导出）**并未合入当前 `main`** | 已在 `main` 稳定发布并持续演进（如单元格回滚、批量列宽、结构化语法诊断、Doris 布局、区域折叠等） | 所有缺口须以当前 `main@96b7fbd` 实码为准 |

### 2.2 架构代差对比

```mermaid
flowchart LR
  subgraph Catio["Catio 当前数据库架构 (96b7fbd)"]
    direction TB
    C_UI["React UI (dbviews / workbench)"]
    C_DB["单模块 src-tauri/src/db (17.5k LOC)"]
    C_NAT["10 个原生 Rust 驱动"]
    C_JDBC["单一通用 CatioJdbcPlugin.java (1.5k LOC)"]
    C_UI --> C_DB
    C_DB --> C_NAT
    C_DB --> C_JDBC
  end

  subgraph DBX["DBX v0.6.79+ 数据库核心架构 (8ba21ed6)"]
    direction TB
    D_UI["前端 + Web Workers (SQL/搜索/PDF)"]
    D_CORE["dbx-core (data/schema/query/safety/backup/ai)"]
    D_SQL["dbx-sql-{core,data,dialect,schema} + 37 Dialect YAMLs"]
    D_DRV["dbx-drivers + 独立驱动 Crates + DuckDB/SQLite Worker"]
    D_AGT["专精 Java/Go Agents (Agent v2 协议 + 驱动商店)"]
    D_UI --> D_CORE
    D_CORE --> D_SQL
    D_CORE --> D_DRV
    D_DRV --> D_AGT
  end
```

---

## 3. 纯数据库全家族引擎覆盖矩阵（57 vs 102）

| 分类 | DBX 纯数据库总数 | Catio 已覆盖（57） | DBX 独有 / 待补齐（45） | 建议补齐时机 |
|---|---|---|---|---|
| **核心关系型 (`sql`)** | 16 | PostgreSQL, MySQL, MariaDB, SQL Server, Oracle, IBM DB2, Firebird, Informix, CockroachDB, IRIS (10) | **Cloud Spanner**, **Dolt (Git SQL)**, **InterSystems Caché**, **JDBCX**, **Custom MySQL**, **Custom PostgreSQL** (6) | Custom PG/MySQL & JDBC 自定义（Phase 0/1）；其余 Phase 3 |
| **轻量 / 嵌入式 / 边缘 (`lightweight`)** | 8 | SQLite, DuckDB, rqlite, H2, MS Access (5) | **Cloudflare D1**, **Turso (libSQL)**, **H2 2.1 Legacy** (3) | Phase 3 |
| **国产 / 信创 (`domestic`)** | 26 | openGauss, GaussDB, KingbaseES, Vastbase, HighGo, KWDB, GoldenDB, GBase 8a, GBase 8s, GreatSQL, PolarDB, TDSQL, TiDB, OceanBase (MySQL), OceanBase (Oracle), 达梦 DM, YashanDB, XuguDB, SUNDB (19) | **神通 OSCAR**, **优炫 UXDB**, **南大通用 GBase 8c**, **星环 Inceptor**, **星环 ArgoDB**, **OpenTenBase**, (`gbase8a` 别名) (6 净增 + 1 别名) | Phase 3（随 Driver Agent 体系补齐深度与国产覆盖） |
| **分析 / 数仓 / 大数据 (`analytics`)** | 25 | ClickHouse, Doris, StarRocks, SelectDB, Databend, Redshift, Snowflake, Trino, Hive, SAP HANA, Teradata, Vertica, Exasol, Kylin, Databricks, BigQuery (16) | **Apache Cloudberry**, **PrestoSQL**, **Apache Kyuubi**, **Apache Impala**, **Apache Spark SQL**, **Apache Ignite**, **Apache Ignite 3**, **Dremio**, **Salesforce (SOQL)** (9) | Phase 3 |
| **文档 / KV / 检索 / 宽列 (`document`)** | 13 | MongoDB, Redis, Elasticsearch (3) | **Valkey**, **Amazon DynamoDB**, **Apache CouchDB**, **Easysearch**, **Meilisearch**, **Apache Solr**, **Manticore Search**, **Apache HBase**, **MongoDB Legacy**, **Cassandra (原生 Go Agent)** (10，注：Catio 已有 Cassandra JDBC 但无原生 Agent) | Valkey/Easysearch/MongoDB Legacy 轻量复用可前置；其余 Phase 3 |
| **向量与图 (`graph_ai`)** | 6 | Neo4j（仅 JDBC，无图渲染） (1) | **Qdrant**, **Milvus**, **Weaviate**, **ChromaDB**, **NebulaGraph** (+ Neo4j 升级原生 Go Agent 与图视图) (5) | Phase 3 |
| **时序 (`timeseries`)** | 7 | TDengine, Apache IoTDB（仅 JDBC） (2) | **InfluxDB (1.x/2.x)**, **InfluxDB 3.x**, **QuestDB**, **VictoriaMetrics**, **CnosDB** (5) | Phase 3 |
| **通用自定义 (`jdbc`)** | 1 | 无自由 URL/JAR 入口（仅固定 27 个 profile） (0) | **通用自定义 JDBC**（用户自填 JDBC URL + Driver Class + 多 JAR） (1) | **Phase 0 / Phase 1 即可低成本补齐** |

> 注：以上合计数为 `Catio 57`（含 Cassandra JDBC 计入 JDBC 组）vs `DBX 102` 纯数据库 Profiles；另 DBX 10 个中间件 Profile（Kafka/RocketMQ/RabbitMQ/Pulsar/MQTT/Nacos/Consul/ZooKeeper/etcd/etcd-v2）按决策 #1 不计入目标。

---

## 4. 13 大纯数据库功能域全景 GAP 矩阵

| # | 功能域 | 当前对齐度 | 核心源码现状与关键 GAP | 归属阶段 |
|---|---|---|---|---|
| **D01** | **连接、传输层与认证安全** | 🔴 极低（含空壳缺陷） | **`NewConnectionModal.tsx` DB-over-SSH 隧道为未接通 UI 空壳**；缺多跳 SSH/SOCKS5/HTTP 代理/共享隧道配置、mTLS 客户端证书、只读模式与临时写入解锁、生产标记与水印、连接探活与空闲断连、URI 解析、6 款工具导入 | **Phase 0** |
| **D02** | **方言、元数据与能力清单底座** | 🟠 部分实现（高差距） | `capabilities.rs` 仅 9 个静态 bool，前后端方言规则分裂；缺声明式能力矩阵、统一 `db-sql` 引擎模块、原生真 DDL 获取接口、完整对象元数据（约束/分区/序列/物化视图/扩展/事件） | **Phase 0** |
| **D03** | **SQL 编辑器与执行引擎** | 🟡 部分实现（中差距） | 主线程同步分析；缺 Web Worker、参数化查询、Gutter 单句运行、区域折叠、Hover 注释与对象跳转、多结果集导航、服务端消息流、多库批量执行、查询耗时分解 | **Phase 1** |
| **D04** | **SQL 文件库与脚本工作流** | 🟠 部分实现（高差距） | 仅扁平 History/Snippets；缺多级文件夹树、文件绑定连接/库/Schema、本地目录挂载监听、全文搜索命中片段、文档书签、VSCode 片段导入 | **Phase 1** |
| **D05** | **数据网格与结果探索** | 🟡 部分实现（中差距） | 缺虚拟/无限滚动、大字段分块读写下载、单元格级回滚、无主键虚拟行编辑、JOIN 查询结果编辑、剪贴板粘贴新增行、Filter/Sort Builder、去重筛选、可固定列查找与冻结首列、外键跳转、Hex/图片/GIS/JSON Diff 查看器、自定义提取器 | **Phase 1** |
| **D06** | **工作区恢复、分屏与全局检索** | 🟠 部分实现（中差距） | 重启丢失标签与草稿；缺多组编辑器分屏、拆窗、跨连接全局速开 (`Cmd+K`)、全库数据内容搜索、统一任务历史中心 | **Phase 1** |
| **D07** | **表结构设计器与全对象管理** | 🔴 低（高差距） | 仅弹窗逐列 ALTER、索引/FK/触发器只看只删、DDL 为近似重建；缺多变更草稿表设计器、原生 DDL、SQLite 自动表重建、索引/FK/约束/触发器/分区可视化创建编辑、建库/建 Schema/物化视图/序列/扩展/事件/存储过程运行、对象浏览器统计 | **Phase 2** |
| **D08** | **Schema Diff（结构对比与同步）** | 🔴 未实现（空白） | **完全空白**；需建设跨连接结构差异树、并排 DDL Diff、重命名检测、依赖拓扑排序、风险影响报告、配置保存与分步部署 | **Phase 2** |
| **D09** | **Data Compare（数据对比与同步）** | 🟠 部分实现（高差距） | 限单对表 + 5,000 行窗口；缺多表批量对比、每表自定义键、字段映射弹窗、缺失目标表处理、配置持久化与大表分批流式比对 | **Phase 2** |
| **D10** | **导入、导出、跨库迁移与 SQL 文件** | 🟠 部分实现（高差距） | 导出内存拼装+近似 DDL+无取消；迁移仅单表纯数据（无多对象结构迁移/DDL 计划/作业树/结果集直传）；导入缺多编码/Excel 选表/范围/冲突策略/流式取消；SQL 文件缺多文件/Include/失败日志导出/按表恢复 | **Phase 2** |
| **D11** | **Driver Agent 架构与专用模型工作区** | 🔴 低（高差距） | 通用 JDBC 难承重任；Redis/Mongo/ES 缺本模型完整工作区；DuckDB 缺文件拖拽即时预览；向量/图/HBase/Dolt/Meilisearch 全空白 | **Phase 3** |
| **D12** | **查询计划、血缘、建模、文档、生成与 DBA/调试** | 🔴 低/空白 | 缺交互计划画布/导出/商业库计划、**字段血缘**、工程 ER（多 Schema/草稿建表同步/图层/导出）、**数据字典/HTML 文档导出**、**45+ 测试数据生成**、**15 种 ORM 代码生成**、**ProcessList/监控看板/用户权限/原生作业/自动备份/PL 调试器** | **Phase 4** |
| **D13** | **AI、MCP 与 CLI 生态** | 🟡 差异化共存 | Catio 已有 25 Skill + 自动化；需补齐 DBX 级 MCP（会话事务/EXPLAIN/Schema 上下文/Redis/Mongo/UI 联动/三档细粒度策略与实时审批）、AI 图表渲染、以及 `catio-cli` | **Phase 5** |

---

## 5. 核心功能域源码级深度剖析与高风险缺陷清单

### 5.1 必须立即修复的阻断性缺陷（源码实证）

1. **DB-over-SSH 隧道未接通后端（UI 空壳）**
   - **代码位置**：`src/components/modals/NewConnectionModal.tsx`（第 565–630 行、第 1104–1232 行）、`src/state/dbConnections.ts`、`src-tauri/src/db/driver.rs`（`ConnectArgs`）。
   - **事实**：弹窗内对非文件数据库展示了「通过 SSH 隧道连接」开关和主机选择器，甚至在预览行硬编码了 `→ 10.0.4.2:5432`；但提交测试连接和保存连接时，`via`/`tunnel` 字段完全未进入 `DbProfile` 和 `ConnectArgs`，后端 `src-tauri/src/db/` 零隧道代码。
   - **利好**：Catio 后端 `src-tauri/src/ssh/conn.rs`（`connect_authenticated`、`JumpSpec`）与 `src-tauri/src/ssh/tunnel.rs`（`open_local_forward`、`LocalForward`）已非常成熟，可直接复用于数据库自动本地端口转发。

2. **Schema SQL 导出使用近似 DDL 且全量内存拼装**
   - **代码位置**：`src/components/workbench/DbWorkbench.tsx`（`runDatabaseExport`，第 215–264 行）、`src-tauri/src/db/commands.rs`（`db_export_database`）。
   - **事实**：逐表拉取 `tableStructure` 后由前端 `buildCreateTableDDL` 拼出简化版 `CREATE TABLE`（丢失分区、引擎、排序规则、检查约束、表达式索引、自增值、注释细节等），后端把所有 INSERT 拼入单个 `String` 通过 IPC 返回前端再写盘，无流式落盘、无取消、无进度，大表会 OOM 或截断。

3. **DataGrid 导出草稿语义不统一 & 历史未合入能力断层**
   - **代码位置**：`src/components/dbviews/DataGrid.tsx`（第 542–625 行）、`src/components/dbviews/ExplainPlanViewer.tsx`。
   - **事实**：`main@96b7fbd` 中 `ExplainPlanViewer.tsx` 仍只有 `tree | summary | json` 且 JSON 为纯 `<pre>`，无任何导出能力；`DataGrid.tsx` 无虚拟滚动、无固定列查找侧栏、网格导出仅限当前页；`StructureView.tsx` 触发器在 JDBC 下恒为空数组（`src-tauri/src/db/drivers/jdbc.rs:481`）。

### 5.2 关键域对比要点摘要

- **连接与安全（D01）**：DBX 的 `ConnectionConfig` 具备完整的生产防护体系——`read_only` + 临时定时 `write_unlock`、`is_production` / `production_databases` + `ConnectionWatermark` 水印、mTLS 客户端证书、6 维超时与 `ConnectionLivenessMessage` 实时健康同步、`init_script`、`attached_databases`、URI 解析、以及 6 款客户端连接导入（DBeaver / Navicat / DataGrip / Another Redis / RDM / SQLark）。Catio 当前均缺位。
- **编辑器与 SQL 库（D03/D04）**：DBX 将 SQL 词法/语法/补全/诊断下沉至 Web Worker + Rust `dbx-sql-core`，具备结构化错误范围、参数化查询 (`:param`/`${var}`)、Gutter 单句运行、Hover 注释与对象定义跳转、多结果集切换、服务端 `PRINT/NOTICE` 消息流、多库批量执行，以及带目录树/连接绑定/本地目录监听/全文检索的 `SqlLibraryPanel`。
- **数据网格（D05）**：DBX `lib/dataGrid/` 的核心体验优势体现在：虚拟/无限滚动、大字段流式分块读写与下载、**单元格级回滚**、**无主键虚拟行编辑**、**JOIN 查询结果回写**、**剪贴板粘贴为新增行**、可视化 Filter/Sort Builder、表头去重值过滤、外键跳转、Hex/图片/GIS 地图/JSON Diff 专业查看器、以及自定义 Copy Extractors。
- **表结构设计器、Diff 与迁移（D07–D10）**：这是专业数据库 IDE 的分水岭。DBX 的 `crates/dbx-sql-schema/` 支撑了多变更统一草稿表设计器（含 SQLite 自动重建、原生 DDL、索引/外键/约束/触发器/分区完整编辑）、完整三步 **Schema Diff**（含依赖拓扑排序与数据丢失影响报告）、多表批量 **Data Compare**、以及带 DDL 转换计划/同实例高速通道/查询结果直传/可保存任务树的 **多对象结构+数据迁移**。

---

## 6. Catio 差异化优势保护清单（对齐过程严禁倒退）

在推进全面对齐时，以下 Catio 独有能力必须作为护城河持续强化并与数据库能力形成乘数效应：

1. **SSH 主机资产与数据库隧道无缝复用**：DBX 需要用户重复配置 SSH 隧道参数；Catio 在 `P0-1` 完成后，可直接关联已保存的 SSH 主机 Profile（含多跳 JumpHost 与密钥/2FA），实现“一台堡垒机资产，SSH 终端 + SFTP + 多数据库连接一键共用”。
2. **多用户 Web Server 架构 (`src-tauri/src/server.rs`)**：所有新增 Phase 0–2 数据库命令必须沿用 Catio 的 `transport.ts`（Desktop IPC / Web HTTP + SSE）双模架构，并保持每用户权限与会话隔离（Web 端大文件流式上传/下载需明确大小上限与安全边界）。
3. **局域网资产与数据库自动扫描发现 (`ScanWizard`)**：扫描发现的新库可直接导入新的安全连接档案（带默认只读/需认证标记）。
4. **内置 25 个多引擎运维/数据库 Skill 与定时任务**：在 Phase 0–2 补齐原生 DDL、Schema Diff、可靠导出、慢查询/计划与安全门禁后，Catio 的 AI Agent 与定时巡检将直接获得更高质量的确定性底层工具。

---

## 7. Phase 0–2 融合实施蓝图（面向 AI Agent，按依赖 DAG 编排）

> **说明**：完整的可执行工程契约（精确文件清单、Rust/TS 接口签名、双端 `lib.rs`+`server.rs` 注册要求、安全不变量、DBX 参考文件与机检 TDD 门禁）已拆分为独立 Agent 蓝图：[docs/superpowers/plans/2026-12-12-dbx-phase0-2-agent-blueprint.md](./superpowers/plans/2026-12-12-dbx-phase0-2-agent-blueprint.md)；融合后的界面交互契约见高保真原型 [docs/prototypes/dbx-parity-phase0-2.html](./prototypes/dbx-parity-phase0-2.html)。本节仅保留阶段与原子 Work Unit 索引（不含人类工期估算）。

---

### Wave 0（Phase 0）：安全止血、传输层贯通与架构筑基（`WU-01`–`WU-03`）

**阶段目标**：解决生产可用性最大的阻断项（内网库连不上、生产库怕误写、配置易出错），并为 Phase 1–2 建立统一的能力清单与 SQL 模块底座。

#### Workstream P0-1：DB-over-SSH 隧道与多层传输通道贯通
- **问题现状**：`NewConnectionModal.tsx` 中 DB SSH 隧道为未接通空壳；不支持 SOCKS5/HTTP 代理与共享隧道配置。
- **参考 DBX**：`crates/dbx-types/src/models/connection.rs`（`TransportLayerConfig` / `SshTunnelConfig` / `ProxyTunnelConfig`）、`crates/dbx-drivers/src/db/{ssh_tunnel,proxy_tunnel,transport_layer_tunnel}.rs`、`components/connection/TunnelProfileManager.vue`。
- **Catio 实施方案**：
  1. **数据模型扩展**：在 `src-tauri/src/db/driver.rs` (`ConnectArgs`) 与 `src/state/dbConnections.ts` (`DbProfile`) 引入 `transport`（支持 `sshHostId` 复用已有 SSH 主机 / 内联 `SshTunnelSpec` / `ProxySpec` SOCKS5 & HTTP / 共享 `tunnelProfileId`；敏感凭据仅随连接请求在内存中透传，不落盘）。
  2. **Rust 隧道宿主层**：新增 `src-tauri/src/db/transport.rs`，复用 `src-tauri/src/ssh/conn.rs` 与 `tunnel.rs::open_local_forward` 在 `127.0.0.1:0` 建立受管本地转发，将实际绑定端口改写注入底层驱动（PG/MySQL/MSSQL/CH/Mongo/Redis/ES/rqlite/JDBC 均自动透明走隧道）；`Driver` 包装层持有隧道句柄，确保 `disconnect` / `test_connection` 结束 / `Drop` 时零泄漏释放，且 `fork_query_session` 复用同一隧道端口。
  3. **前端接线**：修复 `NewConnectionModal.tsx`（消除硬编码 `10.0.4.2:5432`、接入真实主机与共享隧道选择、支持「测试隧道」按钮）；在设置/连接处新增共享隧道 Profile 管理。
- **验收标准**：
  - 通过本地测试 SSH 容器/跳板机，完成 PG / MySQL / Redis / JDBC H2 经 SSH 隧道 `testConnection` → `connect` → 独立查询会话 → `disconnect` 端到端闭环，断开后无残留本地监听端口与僵尸 SSH 会话。
  - 凭据 Debug 脱敏与 Profile 持久化单测证明零 secret 落盘。

#### Workstream P0-2：生产安全护栏、mTLS 与连接生命周期治理
- **参考 DBX**：`crates/dbx-core/src/safety/`（`production_safety.rs`、`write_unlock.rs`）、`components/connection/{ReadOnlySessionControl,ConnectionWatermarkSettings}.vue`、`crates/dbx-types/src/models/connection.rs`。
- **Catio 实施方案**：
  1. **只读模式 + 临时限时写入解锁**：`DbProfile` 增加 `readOnly`、`isProduction`、`productionDatabases`、`color`、`watermark`、`initScript`；后端新增 `src-tauri/src/db/safety.rs` 与命令 `db_unlock_writes` / `db_lock_writes`，在 `db_query`、`db_apply_edits`、`db_exec_batch`、对象管理、导入/迁移/SQL 文件执行等**全部写入口**做服务端强制校验（不仅靠前端按钮禁用）。
  2. **视觉警示与防呆**：生产连接在侧栏、标签页、SQL 编辑器与数据网格显示醒目生产徽标与可配置半透明水印（适配三主题）。
  3. **mTLS 与连接治理**：`ConnectArgs` 补齐 `clientCertPath` / `clientKeyPath` 并在 PG/MySQL/Mongo/HTTP/Redis/JDBC 驱动落实；补齐连接/查询/写入/空闲自动断连超时配置、后台 Keepalive 探活事件推送（断线自动更新侧栏状态与一键重连）；支持连接 URI 粘贴自动填充与**通用自定义 JDBC**（用户自填 URL + Driver Class + 多 JAR）。
- **验收标准**：
  - 只读连接下直接调用后端写 RPC（`db_query` 执行 `UPDATE`/`DROP`、`db_apply_edits`、`db_drop_object`）全部被 Rust 后端拒绝；限时解锁到期后自动恢复只读拦截。
  - 生产连接水印在三主题下清晰不遮挡内容；连接断开后侧栏实时感知并支持无损重连。

#### Workstream P0-3：声明式引擎能力清单与 SQL 方言模块重构
- **参考 DBX**：`crates/dbx-types/src/database_manifest.rs`、`crates/dbx-sql-dialect/`、`plugins/dialects/*.yaml`。
- **Catio 实施方案**：
  1. 将 `src-tauri/src/db/capabilities.rs` 升级为结构化**能力清单**（细化到：`nativeDdl`、`tableDesigner`、`sqliteRebuild`、`constraints`、`partitions`、`sequences`、`triggers`、`schemaDiff`、`dataCompare`、`structureTransfer`、`explainPlan`、`explainFormat`、`multiStatement`、`streamingExport` 等），前后端共享单一真相来源。
  2. 在 `src-tauri/src/db/` 内建立独立、无 I/O 依赖的 `sql/` 子模块（或 workspace 子 crate `catio-sql`），集中承载：标识符引用、类型标准化、SQL 风险分级、语句切分（补齐 Oracle `q'...'`、PG dollar-quote、MSSQL `GO`、存储过程 `DELIMITER`）、以及面向 Phase 2 的表结构 Alter DDL 生成与 Schema Diff 引擎，确保 100% 纯函数高覆盖单测。
- **验收标准**：
  - `capabilities` 与 `sql/` 单元测试覆盖 PG / MySQL / MariaDB / SQLite / DuckDB / SQL Server / Oracle / 达梦 / ClickHouse / JDBC 通用方言；新增能力不再出现前后端判断不一致。

---

### Wave 1（Phase 1）：高频日常核心体验全面对齐（`WU-04`–`WU-08`）

**阶段目标**：把开发者每天使用时间最长的 4 个高频面（**DataGrid、SQL 编辑器、SQL 文件库、工作区/检索**）一次性拉齐到 DBX 体验基准。

#### Workstream P1-1：DataGrid 全面升级（性能、编辑深度与探索能力）
- **参考 DBX**：`components/grid/`、`lib/dataGrid/`（虚拟滚动、大值分块、单元格回滚、虚拟行标识、Filter/Sort Builder、外键跳转、Hex/Image/JSON 查看器、自定义提取器）。
- **Catio 实施方案**：
  1. **性能与大值**：重构 `DataGrid.tsx` 表格主体为**行列双向虚拟滚动**（支持 10,000+ 行与 200+ 宽列流畅滚动），补齐分页模式与无限滚动切换；后端新增大字段截断阈值 + `db_read_large_value_chunk` / `db_download_large_value` 流式读取，避免大 BLOB/TEXT 阻塞界面。
  2. **编辑深度**：
     - 实现**单元格级回滚**（右键/快捷按钮单独撤销某一修改格，不影响其他草稿）。
     - 实现**无主键表的虚拟行标识编辑**（PG `ctid` / SQLite `rowid` / Oracle `ROWID` / 用户显式选唯一键列并校验唯一性）。
     - 实现**剪贴板批量粘贴为新增行**（解析 TSV/CSV 粘贴内容进入新增行草稿并统一走 DML 预览与类型校验）+ **批量插入多行** + **列值批量变换** + **枚举下拉 & 日期时间专用单元格编辑器**。
     - 实现保存前并发冲突保护（可选基于原值 `WHERE` 条件更新检测受影响行数是否匹配）。
  3. **探索、导航与可视化**：
     - 落地**可视化 Filter Builder / Sort Builder**（AND/OR 分组、条件拖拽、右键 `LIKE`/`NOT LIKE`/`=`/`IS NULL` 快捷过滤）与**表头去重值筛选弹窗 (`DISTINCT`)**。
     - 落地**可固定列查找侧栏**、**冻结首列**、**列拖拽排序**、**批量设置像素列宽**、**隐藏相同值列**、**数据类型配色方案**与**自动定时刷新**。
     - 落地**外键关联值提示与一键跳转至关联目标表筛选视图**。
     - 升级 `DatabaseValueInspector`：内置 **Hex 十六进制查看器**、**图片内联预览**、**JSON 树编辑器**与**双单元格/JSON Diff 对比器**；`ResultInsights` 升级支持基础折线/柱状/饼图可视化（对齐 `QueryChart`）。
  4. **复制与提取**：统一网格导出草稿语义（明确开关“包含未保存编辑”）；新增**复制为 `UPDATE` 语句**与**自定义格式提取器**（分隔符/引号/NULL 表现/SQL 批量模式）。
- **验收标准**：
  - 5,000 行 × 100 列宽表滚动无明显掉帧；50MB BLOB/TEXT 单元格打开不冻结 UI 且支持分块查看与完整下载。
  - 单元格级回滚、无主键表编辑、剪贴板粘贴新增行、外键跳转、Filter Builder 均通过组件测试 + 真实 SQLite/PG/MySQL 浏览器 E2E 验收。

#### Workstream P1-2：SQL 编辑器智能引擎与执行体验升级
- **参考 DBX**：`components/editor/`、`lib/sql/`（Workers、Parameters、Hover、Navigation、Gutter Run、MultiDbExecute、ResultSetNavigator、QueryMessagesView）。
- **Catio 实施方案**：
  1. **Web Worker 化分析管线**：将 CST 解析、作用域补全、语法/语义诊断、语句边界切分迁入独立 Web Worker（带请求代际取消），大脚本（100KB–1MB）输入零卡顿。
  2. **IDE 级开发辅助**：
     - **行号槽单句运行按钮 (Gutter Run)** + 可配执行后光标策略。
     - **SQL 参数化查询**（识别 `:name` / `${name}` / `?`，执行前弹参数填写框并记住历史值）。
     - **Hover 悬浮提示**（悬停表名/列名/函数时异步展示表注释、列类型、是否可空与注释）+ **`Ctrl/Cmd + Click` 跳转表结构或 CTE 定义**。
     - **编辑器内查找替换 & 跳转行**、**方言感知区域折叠**、选区一键转 `IN (...)` 列表 / 去注释复制 / 大小写切换。
     - **结构化语法错误与服务器报错行号映射**（点击报错直接高亮定位精确语句与行列）。
  3. **执行引擎增强**：
     - 支持**单次脚本多结果集导航器**（Tab/下拉切换 Result #1, #2...，而非只保留最后一个结果）。
     - 增加**服务端消息面板**（捕获 PG `NOTICE`、MSSQL `PRINT`/消息、MySQL Warnings）与**语句耗时阶段明细**。
     - 新增**多库 / 多连接批量执行对话框**（支持选定多个目标库或目标组，串行/并发执行并逐库汇总回执，写操作强制二次确认）。
- **验收标准**：
  - 500KB SQL 脚本编辑输入延迟 < 16ms；参数化查询、Gutter 运行、多结果集切换、多库执行均通过单测与真实数据库 E2E 验证。

#### Workstream P1-3：SQL 文件库、工作区恢复与全局检索
- **参考 DBX**：`components/layout/{SqlLibraryPanel,SqlFilePanel,WorkspaceBookmarksPanel}.vue`、`components/quick-open/`、`components/search/DatabaseSearchDialog.vue`、`lib/imports/`、`commands/tab_runtime_cache.rs`。
- **Catio 实施方案**：
  1. **SQL 文件库 (`SqlLibraryPanel`)**：在宿主侧栏/数据库工作台内新增多级文件夹树管理的 SQL 文件库，支持每个脚本绑定默认「连接 + 库 + Schema」、批量修改绑定目标、**跨文件全文内容搜索与命中行高亮**、以及**挂载本地目录监听外部变更**（桌面端）与书签收藏。
  2. **工作区持久化恢复**：持久化已开表/SQL/ER/Compare 标签、未保存 SQL 草稿、编辑器光标位置、侧栏宽度与分栏比例（仅存非敏感元数据），重启应用无缝还原；支持**编辑器左右分屏对比**与最近关闭标签恢复 (`Ctrl/Cmd+Shift+T`)。
  3. **跨连接全局速开 (`Cmd+K`) 与全库数据内容搜索**：升级 `DatabaseCommandPalette` 为跨已连/已存资源的全局搜索（连接/库/表/视图/函数/SQL 文件/历史）；新增**全库数据与结构搜索对话框**（指定关键字，在选中 Schema 的多张表/多列中异步搜索命中表与行并一键打开筛选网格）。
  4. **连接导入扩展与加密备份**：扩展 `src/services/connectionImport.ts` 补齐 **DataGrip、Another Redis Desktop Manager、Redis Desktop Manager (RDM)、SQLark**（与现有 DBeaver / Navicat 合并达 6 款）；新增带口令加密的连接与 SQL 片段本地导出/导入备份。
- **验收标准**：
  - 关闭重启后 SQL 草稿、打开标签与光标位置完整恢复；本地文件夹内外部修改 `.sql` 文件后提示重载/覆盖不静默丢稿；6 款工具导出 fixture 均通过解析单测。

---

### Wave 2（Phase 2）：表结构设计器、Schema Diff 与企业级数据管道重做（`WU-09`–`WU-15`）

**阶段目标**：补齐专业数据库客户端与轻量工具之间最深的护城河——**完整可视化表设计、结构对比部署、批量数据对比、以及可取消/流式/可追溯的导入导出与多对象迁移**。

#### Workstream P2-1：完整表结构设计器、原生 DDL 与扩展对象管理
- **参考 DBX**：`components/structure/TableStructureEditor.vue`、`crates/dbx-sql-schema/src/table_structure_sql/`、`crates/dbx-core/src/schema/table_structure_sql/sqlite_rebuild.rs`、`crates/dbx-tauri-schema/src/commands.rs`、`components/objects/`。
- **Catio 实施方案**：
  1. **后端真实 DDL 内省 (`db_table_ddl`)**：为 PG（`pg_catalog` 完整重构含约束/索引/分区/注释）、MySQL/MariaDB（`SHOW CREATE TABLE`）、SQLite（`sqlite_master`）、DuckDB（`duckdb_tables()`）、SQL Server（系统目录精确拼装）、ClickHouse（`SHOW CREATE TABLE`）、Oracle/达梦/JDBC（`DBMS_METADATA.GET_DDL` 或方言查询）提供原生真实 DDL 接口，替代前端近似拼装。
  2. **多变更统一草稿表结构设计器**：重构 `StructureView.tsx` 为可编辑草稿表格：
     - 支持同时新增/修改/重排序/删除多列（含精度/标度、自增/Identity、生成列、字符集/排序规则、默认值表达式、注释）。
     - **补齐索引、外键、CHECK/UNIQUE 约束、触发器、分区的可视化新建与编辑**（不再只看只删），以及表级属性（表注释、MySQL 引擎/字符集/自增起始值、PG Owner）。
     - 统一经后端 `build_table_structure_change_sql` 生成全部 Alter SQL 脚本，经预览审阅后一次性执行并刷新。
     - **SQLite 复杂结构变更自动表重建流水线**：当修改列类型、改 NOT NULL、删主键或改外键时，后端自动生成并在事务内安全执行 `PRAGMA foreign_keys=OFF → 建临时表 → 拷数据 → 替换表 → 重建索引与触发器 → 校验外键完整性`（完整预览 + 失败自动回滚）。
     - 支持**粘贴列定义快速建列**与**一键复制表结构为 TSV / Markdown**。
  3. **数据库与扩展对象生命周期**：
     - 补齐**数据库级管理**（创建/重命名/删库/改属性、SQLite & DuckDB Attach 数据库）与**Schema 级管理**（创建/删除）。
     - 对象树按引擎能力扩展展示：**物化视图、序列 (Sequences)、触发器独立源码编辑、PG 扩展 (Extensions 安装/查看) 与规则、MySQL 定时事件 (Event Editor)**；新增**存储过程/函数参数化调用弹窗**与**对象依赖关系查看**；表节点支持 **Vacuum / Analyze** 维护与懒加载行数/空间统计。
     - 升级 `CatioJdbcPlugin.java`：补齐真实触发器、约束、原生 DDL 查询与多 JDBC 方言适配器，打通 Oracle / 达梦 / DB2 / 国产库的基础结构设计能力。
- **验收标准**：
  - 在 PG / MySQL / SQLite / SQL Server / DuckDB 真实实例上，完成「一次草稿同时增列 + 改类型 + 建联合索引 + 建外键 + 建 CHECK 约束 + 改表注释」统一预览并执行成功；SQLite 改列类型与删主键经重建后数据、索引、触发器零丢失。
  - 原生 DDL 与数据库实际定义一致，不再丢失分区/引擎/约束信息。

#### Workstream P2-2：新建 Schema Diff（结构对比与部署计划）
- **参考 DBX**：`components/diff/SchemaDiff*.vue`、`crates/dbx-sql-schema/src/schema_diff/`。
- **Catio 实施方案**：
  1. **后端对比与同步引擎 (`src-tauri/src/db/schema_diff.rs`)**：
     - 采集源/目标连接的完整标准化结构快照（表、列、主键、索引、外键、CHECK/UNIQUE 约束、触发器、视图、函数、过程、序列）。
     - 支持可配置忽略项（忽略注释、自增值、表空间、字符集/排序规则、Definer、索引顺序等）与字段/表重命名启发式识别。
     - 按外键与对象引用生成**依赖拓扑排序后的同步 SQL 计划**，并自动产出**破坏性风险影响报告**（标出 `DROP TABLE`、`DROP COLUMN`、字段类型收窄、非空约束新增等可能导致数据截断/丢失的操作）。
  2. **前端三步式 Schema Diff 工作区 (`SchemaDiffPane.tsx`)**：
     - Step 1：源/目标选择、比对选项配置、配置保存与复用。
     - Step 2：左侧对象差异树（仅源存在/仅目标存在/存在差异/一致）+ 右侧**并排 DDL Diff 视图**（高亮增删改行）+ 对象勾选。
     - Step 3：影响报告审阅 + 同步 SQL 脚本预览/复制/导出 + 分步安全部署（受生产安全只读门禁约束，支持事务化执行与逐句回执）。
- **验收标准**：
  - 同引擎（PG↔PG、MySQL↔MySQL、SQLite↔SQLite、MSSQL↔MSSQL）在真实测试库完成「比对 → 勾选部分对象 → 部署 → 重比零差异」闭环，且外键依赖表按正确顺序先建父表后建子表、先删子 FK 再删父表。

#### Workstream P2-3：Data Compare 升级（批量多表、字段映射与突破窗口）
- **参考 DBX**：`components/diff/{DataCompareDialog,FieldMappingDialog,DataCompareConfigSelector}.vue`、`crates/dbx-core/src/data/data_compare.rs`。
- **Catio 实施方案**：
  1. 从单对表升级为**多表批量选择与逐表状态总览**，支持每表独立自定义匹配键、跨表**字段名映射弹窗**与缺失目标表处理策略（跳过或自动先建表）。
  2. 将比对引擎迁移至后端分块/流式比对（按主键或唯一键游标分批拉取，突破前端 5,000 行硬限制，同时保留安全上限与取消能力），利用结构化唯一索引元数据精确判定可写性（修复原索引 DTO 仅存显示字符串的问题）。
  3. 支持**对比配置保存与一键复用**，同步执行接入统一任务历史与关闭保护。
- **验收标准**：
  - 真实测试库完成 10 张表、单表 50,000+ 行的批量对比与勾选同步，支持中途取消且不锁死连接。

#### Workstream P2-4：统一后台任务中心 + 流式导出 + 完整导入 + SQL 文件增强
- **参考 DBX**：`crates/dbx-core/src/data/{database_export,table_export,query_result_export,table_import,sql_file_import}.rs`、`crates/dbx-core/src/persistence/task_history.rs`、`components/export/`、`components/import/`.
- **Catio 实施方案**：
  1. **统一任务调度与历史持久化 (`src-tauri/src/db/task_history.rs`)**：为所有长耗时数据作业（导入、导出、迁移、SQL 文件执行、Schema/Data 同步）分配唯一 `operationId`，事件进度严格按 `operationId` 隔离，结果与明细落盘持久化供随时查看与失败重试。
  2. **流式后端导出重构**：
     - 桌面端直接流式写入目标文件，Web 端落盘至会话受管临时文件后通过 HTTP 流式下载（不再把整库 SQL 塞进单个 JSON IPC 响应）。
     - 统一导出范围选择（当前页 / 选中行 / 全查询结果 / 全表 / 多表整库）与原生真实 DDL 选项；支持 CSV 自定义分隔符/引号/NULL 标记、JSON、Markdown、HTML、多 Sheet XLSX（含附带 SQL Sheet）、SQL 多种 INSERT 模式（单行/批量/INSERT IGNORE/ON DUPLICATE/UPSERT）；支持**计数与导出全阶段取消**、最近/首选目录记忆、导出后一键在文件管理器定位。
  3. **完整表数据导入升级**：
     - 在现有 SHA-256 预览重验基础上，补齐**多字符编码（UTF-8 / GBK / GB18030 / Shift-JIS / UTF-16）**、**Excel 多工作表选择与起止行/列范围**、**冲突处理策略（报错中止 / 跳过 / 覆盖更新 Upsert）**、以及**后端流式批处理与任务取消**。
  4. **SQL 文件执行增强**：
     - 支持**多 `.sql` 文件按顺序批量执行**、解析 `SOURCE` / `\i` Include 引用、**失败语句自动输出独立错误日志并可一键导出**、支持从 SQL Dump 中**挑选指定表恢复**，补齐 Oracle `q-quote` 跨块切分。
- **验收标准**：
  - 导出 100 万行表到 CSV/SQL 内存占用稳定受控（< 150MB）且中途取消 2 秒内中止；GBK 编码 CSV 与多 Sheet Excel 导入真库数据零乱码、冲突策略符合预期。

#### Workstream P2-5：多对象结构 + 数据跨库迁移重做
- **参考 DBX**：`components/transfer/{DataTransferDialog,ObjectSelectionTree,TransferTaskTree,QueryResultTransferDialog}.vue`、`crates/dbx-core/src/data/transfer/`（`structure_plan.rs`、`ddl_plan.rs`、`mysql_local_copy.rs`）。
- **Catio 实施方案**：
  1. **多对象选择与后端结构迁移计划**：支持从源库通过对象树批量选择多张表/视图/索引/外键/序列/注释；后端基于目标方言真实生成**结构迁移计划摘要 + 完整可执行 DDL 预览**（含跨引擎数据类型映射表、依赖顺序排序、以及执行前服务端目标状态重验与并发锁门禁）。
  2. **高速写入通道与结果集直传**：同实例跨库（如 MySQL 同实例）优先走 `INSERT INTO target SELECT ...` 服务端直拷通道；跨实例支持流式分批读写 + `operationId` 实时进度与取消；新增**查询结果集一键迁移入目标表（支持自动按结果列建表）**。
  3. **可保存的迁移作业树 (`TransferTaskTree`)**：支持将复杂跨库迁移配置（仅存结构映射与目标连接 ID，不含明文密码）持久化分组保存、复制与反复执行。
- **验收标准**：
  - 真实完成 PG → MySQL、MySQL → PG、SQLite → PG 的多表「结构 + 索引 + 外键 + 数据」端到端迁移与类型保真核验；保存后的迁移作业可反复调度且覆盖模式强制二次确认。

---

## 8. 后续阶段规划概要（Phase 3–5，待 Phase 0–2 达标后启动）

> 以下阶段已在全景分析中完整锚定，当前不分散 Phase 0–2 精力，待前序基座与核心体验对齐后按序推进。

### Phase 3：模块化 Driver Agent 架构、企业级鉴权与专用数据模型工作区（Wave 3）
- **Driver Agent 化与引擎扩容**：将单一 `CatioJdbcPlugin` 演进为标准 Agent v2 协议 + 专精 Java/Go Agent 集合（优先 Oracle Go/OCI、达梦、DB2、国产信创全系、云原生 Cloudflare D1/Turso/Spanner、大数据与时序引擎），建设**内置驱动商店**（Maven 依赖包、离线 Zip 导出/导入、内置 JRE 管理、Runtime 进程监控与启停），向 DBX 的 **102 个纯数据库 Profile** 全面看齐。
- **云数据库与企业级原生鉴权体系**：SQL Server **Microsoft Entra ID (Azure AD)** 交互式/令牌认证、**Hive Kerberos**（Principal / `krb5.conf` / JAAS）、**Oracle OCI 进程级隔离环境**（单连接 `NLS_LANG` / `TNS_ADMIN` / ADB Wallet / `SYSDBA`）、**Salesforce OAuth 2.0**（Browser / Device Code / Refresh）、以及 Spanner / Cloudflare D1 / 达梦 SSL 专属配置。
- **Oracle / 国产库深度对象管理 & OLAP 数仓物理结构**：Oracle Package/Body 成员浏览与安全重命名、UDT 自定义类型演进、Database Links 与 `@dblink` 补全、无效对象批量重编译、SQL Server Linked Servers 目录树、达梦用户/角色独立管理、虚谷表空间/公共同义词/看板、OceanBase 表克隆；StarRocks/Doris 分桶/排序键/动态分区/Multi-Catalog、PG Foreign Table (FDW) 外部表与 Greenplum 分布键。
- **4 大核心专用工作区重构**：
  - **Redis 完整工作区**：目录树/分组、拖拽框选批量操作、8+ 值编解码器（Base64/Gzip/Java/MsgPack/PHP/Pickle/Protobuf）、全库 Value 搜索、Stream + 消费组 + Pending、Hash 字段 TTL、RedisJSON、Pub/Sub、Slowlog、监控看板。
  - **MongoDB 完整工作区**：树/JSON/表三态文档编辑与 BSON 保真、索引管理、聚合与 Explain、GridFS 文件管理、JS Script Worker、SQL-to-Mongo、导入导出与 Dump/Restore。
  - **搜索与文件型工作区**：Elasticsearch Index Metadata & Query Profile 性能树、Meilisearch 多页控制台、Solr Admin；DuckDB 拖拽 Parquet/CSV/JSON 即时预览与导出（同步承接 Phase 0–2 延后的 Parquet 导入、导入列生成器与 MySQL `LOAD DATA`）。
  - **新兴数据模型工作区**：向量库（Qdrant / Milvus / Weaviate / ChromaDB `VectorBrowser`）、图数据库（Neo4j / NebulaGraph `GraphResultView` + Cypher/nGQL 补全）、宽列（HBase）、版本化数据库（Dolt Git Diff）。

### Phase 4：高级分析、工程建模、代码/数据生成与重型生产变更/DBA 套件（Wave 4）
- **查询分析闭环**：`ExplainPlanViewer` 升级交互式计划画布 + JSON/CSV/HTML/XLSX/SVG/PNG 导出 + SQL Server / Oracle / DB2 / 虚谷等计划适配；落地**字段级血缘分析 (`FieldLineage`)**；按需补齐 GIS Leaflet 地理空间查看、`.dbx-result` 离线结果归档、多窗口拆窗与代码/表格卡片快照。
- **建模、文档与生产力生成套件**：ER 图升级为多 Schema 工程建模画布（ELK/LTR 避障布局、图层分组、隐式外键匹配、画布建草稿表并生成同步 DDL、SVG/PNG/DBML 导出）；落地**交互式 HTML 数据库文档与 PDF/Excel/Markdown 数据字典**、**45+ 种领域测试数据生成器**、**15 种语言/框架 ORM 模型代码生成器**。
- **重型生产变更安全引擎**：MySQL Online Schema Change（`gh-ost` / `pt-osc`）进度探针、两阶段提交（2PC）跨实例脚本执行、以及 Schema + Data 联合修复计划编排（`JointCorrectionPlan`）。
- **DBA 运维、内建流式定时备份与 PL/SQL 调试**：ProcessList & Kill、会话深度诊断与进程内存观测、配置变更审计治理、MySQL/PG/Redis/虚谷实时监控看板、SQL Server Activity Trace、可视化用户/角色权限管理、Oracle/达梦原生定时作业管理、**后台守护定时自动备份（内建 Rust 流式 SQL + 一致性快照引擎，外加 SQLite 热备 / Oracle Data Pump 目录管理 / 达梦 `dexp` / MongoDB Dump / Navicat `.nb3`）**、以及 **PL/SQL 存储过程断点调试器**。

### Phase 5：MCP 治理升级、独立 CLI 与系统深度集成（按需收口）
- **MCP 全面升级**：扩充至覆盖显式会话事务、EXPLAIN、Schema 检索、连接管理 4 工具、Redis/Mongo、Salesforce 安全写及桌面 UI 联动；支持 **MCP Streamable HTTP Server + Token 轮换**、三档策略（`read_only`/`safe_write`/`high_risk_write`）+ 桌面实时审批弹窗 + **独立 MCP 调用审计历史与保留期清理**；AI 侧补齐历史风险分析与回滚建议、工具调用审批流、富 HTML 预览与 Prompt 模板。
- **独立 CLI (`catio-cli`)**：不仅提供 `--json` 查询，还对齐 `dbx-cli` 的 `context`（为外部 Agent 导出精简 Schema 上下文）、`dbml`、`docs`（CI 无头生成文档）、`doctor`、`open`（唤起桌面端打开表）与 `agent setup`。
- **操作系统与云同步集成**：OS 文件关联（双击 `.sqlite`/`.duckdb`/`.sql` 直开）、`catio://` Deep Link 协议、安全凭据迁移向导，以及桌面单机可选 WebDAV / S3 / Gist 同步。

> **源码核实附注（DBX `8ba21ed6` 本身不存在的能力，不列为对标 GAP）**：
> 1. 通用 PG/MySQL 的 AWS RDS IAM / GCP IAM 令牌认证（DBX 仅实现 Entra ID / Kerberos / Salesforce OAuth）；
> 2. 外部 `pg_dump` / `mysqldump` 进程封装（DBX PG/MySQL 备份均走内建流式 SQL + 快照会话）；
> 3. SQL 事务保存点（`SAVEPOINT`）可视化控制；
> 4. DataGrid 冻结任意多列（DBX 同样仅支持冻结首列）；
> 5. 拖拽式可视化查询构造器（Visual Query Builder）与数据透视表（Pivot Table）；
> 6. Data Compare 自定义 `WHERE`/浮点容差，以及 Schema Diff 导出 HTML/MD 报告。

---

## 9. 关键源码交叉索引

| 领域 | Catio 当前核心源码 | DBX (`8ba21ed6`) 对标参考源码 |
|---|---|---|
| 引擎清单与驱动 | `src/services/dbEngines.ts`、`src-tauri/src/db/driver.rs`、`src-tauri/src/db/drivers/`、`src-tauri/jdbc-plugin/` | `plugins/connection-types/profiles/catalog.yaml`、`crates/dbx-types/src/database_manifest.rs`、`crates/dbx-drivers/`、`agents/drivers/` |
| 连接、隧道与安全 | `src/components/modals/NewConnectionModal.tsx`、`src/state/dbConnections.ts`、`src-tauri/src/ssh/{conn,tunnel}.rs` | `crates/dbx-types/src/models/connection.rs`、`crates/dbx-drivers/src/db/{ssh_tunnel,proxy_tunnel,transport_layer_tunnel}.rs`、`crates/dbx-core/src/safety/` |
| SQL 编辑器与文件库 | `src/components/dbviews/{SqlConsole,SqlEditor}.tsx`、`src/components/panels/{HistoryPanel,SnippetsPanel}.tsx` | `apps/desktop/src/components/editor/`、`apps/desktop/src/lib/sql/`、`crates/dbx-sql-core/`、`apps/desktop/src/components/layout/SqlLibraryPanel.vue` |
| 数据网格 | `src/components/dbviews/{DataGrid,ResultInsights}.tsx` | `apps/desktop/src/components/grid/`、`apps/desktop/src/lib/dataGrid/`、`crates/dbx-sql-data/` |
| 表结构与对象 | `src/components/dbviews/{StructureView,structureDdl}.tsx`、`src/components/workbench/SchemaBrowser.tsx`、`src-tauri/src/db/db_admin_sql.rs` | `apps/desktop/src/components/structure/`、`apps/desktop/src/components/objects/`、`crates/dbx-sql-schema/src/table_structure_sql/`、`crates/dbx-tauri-schema/` |
| Diff / 迁移 / 导入导出 | `src/components/workbench/ComparePane.tsx`、`src/components/dbviews/{DataTransferDialog,TableImportDialog,DatabaseExportDialog,SqlFileDialog}.tsx` | `apps/desktop/src/components/diff/`、`apps/desktop/src/components/transfer/`、`apps/desktop/src/components/export/`、`crates/dbx-core/src/data/`、`crates/dbx-sql-schema/src/schema_diff/` |
| 计划、血缘与建模文档 | `src/components/dbviews/{ExplainPlanViewer,ERDiagram}.tsx` | `apps/desktop/src/components/{explain,lineage,diagram,docs,generate}/`、`apps/desktop/src/lib/{diagram,docs,model}/` |
| 专用库、DBA 与调试 | `src/components/dbviews/RedisKeyspaceView.tsx` | `apps/desktop/src/components/{redis,document,vector,graph,hbase,meilisearch,dolt,admin,debug,backup}/`、`crates/dbx-core/src/query/pl_debug/` |
| AI / MCP / CLI | `src-tauri/src/mcp/core.rs`、`src-tauri/src/agent/`、`src/services/skillCatalog.ts` | `crates/dbx-mcp/src/server.rs`、`crates/dbx-core/src/ai/`、`crates/dbx-cli/` |
