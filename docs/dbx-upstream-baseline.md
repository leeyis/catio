# DBX 上游基线与增量核对

## 最新审查基线（2026-12-12 全景复核与边界定稿）

- 通过 `git ls-remote https://github.com/t8y2/dbx HEAD` 与只读仓库核对，上游默认分支 `main` 已演进至 **`8ba21ed6bdca411355993c0f86ccbfd3c5fe2b92`**（commit 时间 `2026-12-12 11:36:03 +08:00`，对应 `v0.6.79+`，subject：`fix(grid): stop duplicating the ORDER BY column after sort`）。
- 对应 Catio 审查基线为本地 `main@96b7fbd`。
- 上游结构演进摘要：多 crate Rust workspace（22 crates）、`catalog.yaml` 扩展至 112 个 Profile（其中 **102 个纯数据库 Profile** + 10 个中间件/配置中心 Profile）、55 个专精 Java/Go Driver Agents、37 个 YAML 方言定义、822 个 Tauri 命令 + 70 个独立 Schema 命令、54 个 MCP 工具与独立 CLI。
- **已确认对齐边界**：排除中间件与配置中心（Kafka/RocketMQ/RabbitMQ/Pulsar/MQTT/Nacos/Consul/ZooKeeper/etcd）；不复刻第三方沙箱插件市场与 SDK；集中资源优先攻克 **Phase 0–2**（DB-over-SSH 传输层与生产安全护栏 → DataGrid/SQL 编辑器/SQL 文件库/工作区 → 表结构设计器/原生 DDL/Schema Diff/Data Compare/流式导入导出与多对象迁移）。
- 完整源码级 GAP 分析、纯数据库 57 vs 102 引擎矩阵与 Phase 0–2 工程蓝图见：[catio-vs-dbx-gap-2026-12-12.md](./catio-vs-dbx-gap-2026-12-12.md)。

## 历史审查基线（2026-10-06 第二次核对）

- 本轮界面 / 功能差距复核时，上游默认 main 已到 `f9ee05fd7da74d4a3b8691b87e369597e97aadf8`，commit 时间 `2026-10-06T21:59:37+08:00`，subject：`feat(explain): show JSON plans in a read-only editor with copy`。
- 已以 `ls-remote` 核对并 fetch，新只读快照在 `.worktrees/dbx-review-f9ee05f`。上一实施快照 `8025519` 不移动、不将旧验收改称新版本验收。
- 新增 6 commits：计划导出、JSON 计划只读编辑器 / 复制、可固定列查找侧栏、Redis 拖选键、Mongo 嵌套操作符 / 选项建议，以及按方言嵌套块注释。
- 本轮仅审查与文档更新，Catio 产品源码仍为上一轮 `9cc7a48`。分项结论、代码定位、待核验风险与建议顺序见 [当前差距复核](./dbx-current-gap-review.md)。

## 上一实施批次基线（2026-10-06 首次核对）

用户要求参考最新 DBX 项目代码，而不是长期冻结在旧基线。后续以**上游默认分支 main 的代码快照**为目标，不把它混同为已发布稳定安装包。

- 上游：`https://github.com/t8y2/dbx.git`
- 通过 `git ls-remote --symref origin HEAD` 确认默认分支 `main`。
- 当前核对到的 HEAD：`8025519039cf82bf6192cc0a3bbaf5f323c6a8ee`。
- commit 时间：`2026-10-06T18:59:18+08:00`；subject：`feat(transfer): add structure transfer plan summary`。
- 旧基线：`046ae4cfb4a3a4675886b721ccad0b05c77d1ec1`，commit 时间 `2026-10-01T23:58:20+08:00`。
- `git rev-list --count 046ae4c..8025519` 为 **232 commits**。这不是 232 项缺失能力，其中包含修复、文案、CI、非数据库功能和重复演进。
- 旧只读参考保留在 `.worktrees/dbx-reference`，HEAD 未移动；新快照在 `.worktrees/dbx-latest-reference`（detached HEAD）。未执行 DBX 的应用、安装脚本或构建。

此前所有实现 / 测试 / 截图继续保留原基线和原验收范围，不能追溯改称已对齐最新版本。更新参考代码本身也不等于 Catio 功能已更新。

## 与既有工作流相关的增量

| 方向 | 在上游提交 / 源码中确认的增量 | Catio 后续处理 |
|---|---|---|
| 1 编辑器 | `d757238` CREATE / ALTER 数据类型补全；`971a95a` 全词匹配的关键字大小写替换；`c7c54c8` 函数参数示例配置；`7604238` 格式化逗号位置；`8124247` / `67b9565` 风险扫描使用连接方言词法规则 | 在已有方言 / CST / 函数 / 裸列能力上补新场景，逐项核对而非直接把所有增量判缺；不降低执行范围或安全门禁 |
| 6 查询分析 | `32789b1` 虚谷估算计划；`4dbbfec` 默认计划视图；查询 / 结构 DDL 快捷入口 | 更多驱动仍需真实实例；入口按 Catio ACTION-MAP 组织，不能照搬为重复工具栏 |
| 5 导入 | `0b360aa` 无表头数据按目标字段顺序映射；`c246a2c` 映射 select 的深色主题；现有五阶段导入向导有来源、选项、映射、确认、执行和请求代际隔离 | 当前 Catio 表导入仍按现有解析器格式，未提供无表头 / 工作表 / 编码选项；先补当前真实能力的分步确认与回执，不显示无实现选项 |
| 5 导出 | `02bc0cf` 最近 / 首选目录；`b10c543` 导出后打开目录；`558b22b` 保留原始语言选项；`4cab7ab` 计数期间取消 | 需补可信保存 / 浏览器下载语义、范围确认、任务取消与目录设置。当前元数据重建 DDL 不是原始 DDL，不能当成完整备份 |
| 5 迁移 | `bf68b93` 纯结构迁移 SQL 预览；`8025519` Schema / 表 / 索引 / FK / 序列 / 注释的操作计划摘要及执行时重验 | 当前 Catio 数据迁移不等价于完整结构迁移；保留计划 / SQL 预览、依赖顺序、目标重验为明确缺口，不用静态摘要冒充后端计划 |
| 7 专用工作区 | Mongo 构造器 / 操作符 / 字段补全与 BSON 统计改进；Redis JSON 格式化；新增 CouchDB | 原 Mongo / Redis / ES / DuckDB 工作流目标不取消；CouchDB 属于新增引擎候选，不直接塞一个未实现连接入口 |
| 横向能力 | 大图虚拟化、unique / virtual row identifier、分页总数修复、更多元数据 / 对象状态、数据对比配置 | 逐模块核对是否已有等价能力；继续保护类型、对象身份、草稿和真实回执。主外框 / SSH / SFTP / MCP 不因追上游被替换 |

已实际阅读新旧 `TableImportDialog.vue`、`DatabaseExportDialog.vue`、`DataTransferDialog.vue` 的差异（3 文件，138 增 / 37 删）；其余条目来自相应路径的提交记录，仍需进一步代码级和行为核验，不是完整新版本审计。

## 后续核对方式

1. 每个新的实施批次开始前核对上游默认分支 HEAD；不创建定时自动任务。
2. 记录核对到的 SHA 和时间，读相关模块差异；该批实现 / 验收仍绑定明确快照，避免移动目标。
3. 保留旧基线和已有证据。发现新能力时并入 `1 → 6 → 5 → 7 → 8` 的差距清单，不取消原未完项。
4. 不以 commit 数量、拉取成功或按钮增加宣称已完成对齐。最新上游也只是参考，仍须满足 Catio 的权限、资源、主题与生命周期边界。
