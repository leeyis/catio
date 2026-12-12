//! Built-in operational and database skill catalog shipped with Catio.
//!
//! Covers 25 curated read-only / read-only-preferred runbooks across Linux/AI GPU
//! servers (incorporating `beishangye/gpu-infra-probe` hardware rules), Docker/K8s,
//! security/SSL/backup/change/postmortem workflows, and multi-engine databases
//! including Greenplum (GP), StarRocks, Dameng (DM8), Oracle, MySQL, PostgreSQL,
//! Redis, Elasticsearch, ClickHouse, and MongoDB.

use super::types::{Skill, SkillCategory, SkillRisk, SkillScope, SkillSource, SkillTargetKind};

pub const BUILTIN_CATALOG_VERSION: u32 = 1;

struct BuiltinSpec {
    id: &'static str,
    slug: &'static str,
    name: &'static str,
    name_en: &'static str,
    description: &'static str,
    description_en: &'static str,
    category: SkillCategory,
    target_kind: SkillTargetKind,
    engines: &'static [&'static str],
    tags: &'static [&'static str],
    risk_policy: SkillRisk,
    save_report: bool,
    prompt_template: &'static str,
}

impl BuiltinSpec {
    fn into_skill(&self, owner_id: &str) -> Skill {
        Skill {
            id: self.id.into(),
            name: self.name.into(),
            scope: SkillScope::Global,
            target_ref: None,
            prompt_template: self.prompt_template.into(),
            risk_policy: self.risk_policy.clone(),
            source: SkillSource::Builtin {
                catalog_version: BUILTIN_CATALOG_VERSION,
            },
            version: BUILTIN_CATALOG_VERSION,
            enabled: true,
            owner_id: owner_id.into(),
            slug: self.slug.into(),
            description: self.description.into(),
            name_en: Some(self.name_en.into()),
            description_en: Some(self.description_en.into()),
            category: Some(self.category),
            target_kind: self.target_kind,
            engines: self.engines.iter().map(|s| (*s).into()).collect(),
            tags: self.tags.iter().map(|s| (*s).into()).collect(),
            save_report: self.save_report,
        }
    }
}

/// Returns the complete built-in skill catalog scoped to `owner_id`.
pub fn catalog(owner_id: &str) -> Vec<Skill> {
    SPECS.iter().map(|spec| spec.into_skill(owner_id)).collect()
}

/// Returns true if `id` belongs to a built-in skill in the catalog.
pub fn is_builtin_id(id: &str) -> bool {
    SPECS.iter().any(|spec| spec.id == id)
}

/// Looks up one built-in skill by ID.
pub fn find_by_id(id: &str, owner_id: &str) -> Option<Skill> {
    SPECS
        .iter()
        .find(|spec| spec.id == id)
        .map(|spec| spec.into_skill(owner_id))
}

const SPECS: &[BuiltinSpec] = &[
    // =========================================================================
    // 一、主机、AI GPU 与容器运维（8 个 · SSH）
    // =========================================================================
    BuiltinSpec {
        id: "builtin-linux-health",
        slug: "linux-health",
        name: "Linux 主机与 GPU 综合体检",
        name_en: "Linux Host & GPU Health Check",
        description: "USE 60 秒全系统体检；自动探测 NVIDIA GPU 并执行逐卡负载/温度/功耗/ECC/Xid/PCIe/NVLink 体检",
        description_en: "60-second USE host triage with automatic per-card NVIDIA GPU health inspection",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["linux", "host", "use", "gpu", "nvidia", "ai", "体检", "巡检", "主机", "显卡"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对主机 {{target}} ({{host}}) 执行全面且有界的只读健康体检（严禁修改配置、清理文件或重启服务）：

## 阶段一：系统资源 USE 快速分诊（Utilization / Saturation / Errors）
1. 基础与负载：`uptime && nproc && uname -r`
2. CPU 与调度饱和度：`vmstat 1 3`（关注 us/sy/wa/st 与 r 运行队列相对核心数）
3. 内存与 Swap：`free -h && awk '/MemTotal|MemAvailable|SwapTotal|SwapFree|Slab|Dirty/{print}' /proc/meminfo`
4. 磁盘空间与 Inode：`timeout 10 df -hTl && timeout 10 df -i`（`-l` 防远端 NFS 挂死；使用率 >=80% 警告，>=90% 严重）
5. 磁盘 IO 延迟：`iostat -xz 1 2 2>/dev/null || head -n 30 /proc/diskstats`（关注 %util、await、avgqu-sz）
6. 网络与连接状态：`ss -s 2>/dev/null || nstat -az 2>/dev/null | head -n 25` 与 `ip -s link`（关注丢包/错包/重传）
7. 内核异常日志：`dmesg -T 2>/dev/null | grep -iE 'oom|error|fail|nvrm|xid|i/o|mce' | tail -n 50 || journalctl -k -n 50 --no-pager 2>/dev/null | grep -iE 'oom|error|fail|nvrm|xid|i/o|mce'`（若均无权限明确标 N/A，不伪造正常）

## 阶段二：AI 服务器 GPU 自动探测与逐卡体检（参考 gpu-infra-probe）
先探测：`command -v nvidia-smi >/dev/null && timeout 30 nvidia-smi -L`（**所有 GPU/加速卡命令必须包裹 `timeout 30`**，含 `nvidia-smi`/`rocm-smi`/`npu-smi`/`lspci`，防止 Xid 79 掉卡永久挂死）。
若检测到 NVIDIA GPU（若为 AMD/昇腾卡顺带执行 `timeout 30 rocm-smi` / `timeout 30 npu-smi info`），执行逐卡体检与独立评分（7 项计分指标：①温度 ②功耗 ③ECC ④Retired Pages/Row Remapping ⑤内核 Xid ⑥PCIe 能力 ⑦NVLink 带宽，P-State 仅展示不计分；每卡 100 分起算，`error` -20、`warn` -5，最低 0；纯 PCIe 无 NVLink 卡有效覆盖上限 6/7 不扣分；**无任何有效判定项时评分标 `N/A`，绝不判 100 分**；整机 GPU 分取最差卡）：
1. 规格、负载、显存、温度、功耗、P-State：`timeout 30 nvidia-smi --query-gpu=index,name,uuid,pci.bus_id,driver_version,utilization.gpu,utilization.memory,memory.used,memory.total,temperature.gpu,power.draw,power.limit,pstate --format=csv`
   - 温度阈值：H100/H200 (`ok<=78°C`, `warn<=85°C`, `>85°C error`)，A100/A800 (`ok<=76°C`, `warn<=83°C`, `>83°C error`)，通用默认 (`ok<=75°C`, `warn<=82°C`, `>82°C error`)；必要时查 `timeout 30 nvidia-smi -q -d PERFORMANCE` 核对 `Clocks Event/Throttle Reasons`
   - 功耗规则：满载贴 TDP (98%~102%) 属正常工况仅标 `info` 不扣分；仅超出 Power Limit >102% 判 `warn`；兼容 R580 驱动 `Average/Instantaneous Power Draw` 与 `Current Power Limit` 字段
   - P-State：空闲 P8 属省电常态，只展示不扣分
2. ECC、Retired Pages 与 Row Remapping：
   - `timeout 30 nvidia-smi -q -d ECC`（4 象限分级：Volatile DBE > 0 判 `error`；Aggregate DBE > 0 标历史高风险 `warn`；Volatile SBE > 0 判 `warn`；仅 Aggregate SBE > 0 标 `info` 历史提示）
   - Retired Pages 与 Ampere/Hopper 硬件 Row Remapping：`timeout 30 nvidia-smi --query-gpu=index,pci.bus_id,retired_pages.pending --format=csv` 与 `timeout 30 nvidia-smi --query-remapped-rows=gpu_bus_id,remapped_rows.correctable,remapped_rows.uncorrectable,remapped_rows.pending,remapped_rows.failure --format=csv`（R580 返回 `[N/A]` 时回退解析 `timeout 30 nvidia-smi -q` 的 `Retired Pages` / `Remapped Rows` 段；`retired_pages.pending=Yes` 或 `remapped_rows.failure=Yes` 判 `error`，`remapped_rows.pending=Yes` 判 `warn` 建议重启复验）
3. 内核 Xid 与 PCI Bus 归属：从 `dmesg -T`（或 `journalctl -k --no-pager`）提取 NVRM/Xid，致命送修级 (`48/62/63/64/79/94/95` 及 Hopper/R580 `119/120/144-150` → `error`)、关注级 (`13/31/32/43/45/74/92` → `warn`)；**归一化 PCI Bus ID**（如 `00000000:3B:00.0` ↔ `0000:3b:00.0`）后归属到卡（未命中任何 GPU 的 NVSwitch/PCIe 桥事件单独列出）
4. PCIe 链路能力与 NVLink 带宽：`timeout 30 nvidia-smi --query-gpu=index,pci.bus_id,pcie.link.gen.gpumax,pcie.link.gen.gpucurrent,pcie.link.gen.hostmax,pcie.link.width.max,pcie.link.width.current --format=csv`（空闲 `gpucurrent < gpumax` 为 ASPM 省电不扣分；宽度下降或 `gpumax > hostmax` 判 `warn`）；多卡查 `timeout 30 nvidia-smi nvlink -s` 与 `timeout 30 nvidia-smi topo -m`（忽略 ANSI 转义；单条 lane 降速/N/A 判 `warn`，多条/全部中断判 `error`）。

按「总体健康结论 → 系统资源指标表 → GPU 逐卡体检表（如有，含覆盖率 x/7）→ 异常证据链 → 分级处置建议」输出。"#,
    },
    BuiltinSpec {
        id: "builtin-gpu-probe",
        slug: "gpu-probe",
        name: "AI 服务器 GPU 深度巡检",
        name_en: "AI Server GPU Deep Probe",
        description: "逐卡检查负载、显存、温度、功耗、ECC、Xid、Retired Pages、PCIe 能力与 NVLink 带宽",
        description_en: "Per-GPU hardware probe covering utilization, thermal, power, ECC, Xid, Retired Pages, PCIe & NVLink",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &[
            "gpu", "gpu-infra-probe", "nvidia", "h100", "h200", "a100", "a800", "a10", "xid",
            "ecc", "nvlink", "pcie", "ai", "显卡", "算力",
        ],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 AI 服务器 {{target}} ({{host}}) 执行 GPU 硬件深度巡检与排障（参考 `gpu-infra-probe` 规则；严格只读，**所有 GPU/IB/PCI 外部命令必须包裹 `timeout 30`** 防止掉卡挂死）：

1. **可见性与驱动基线**：
   - 执行 `timeout 30 nvidia-smi -L`、获取 Driver/CUDA 版本，对比 `timeout 30 lspci -nn -d 10de: | grep -iE '3D controller|VGA compatible controller|Display controller'` 可见 NVIDIA 计算/显示卡数与 `nvidia-smi` 卡数是否一致（严格排除 BMC ASPEED VGA、NVSwitch Bridge、音频与网卡，精准识别 Xid 79 掉卡）。
   - 多卡 NVSwitch 机型顺检 `systemctl is-active nvidia-fabricmanager 2>/dev/null`。
2. **逐卡负载、参数与计算进程**：
   - `timeout 30 nvidia-smi --query-gpu=index,name,uuid,pci.bus_id,utilization.gpu,utilization.memory,memory.used,memory.total,temperature.gpu,power.draw,power.limit,clocks.current.sm,clocks.max.sm,pstate --format=csv`
   - `timeout 30 nvidia-smi --query-compute-apps=gpu_uuid,pid,process_name,used_memory --format=csv`
   - 注意 R580 驱动兼容：若 `--query-gpu` 功耗或 UUID 为 N/A，回退解析 `timeout 30 nvidia-smi -q`（兼容 `GPU UUID`、`Instantaneous/Average Power Draw`、`Current Power Limit`）。
3. **温度、限频、功耗与 P-State 判定（不把正常工况当故障）**：
   - 温度按型号覆写：H100/H200 (`ok<=78°C`, `warn<=85°C`, `>85°C error`)、A100/A800 (`ok<=76°C`, `warn<=83°C`, `>83°C error`)、其余默认 (`ok<=75°C`, `warn<=82°C`, `>82°C error`)；结合 `timeout 30 nvidia-smi -q -d PERFORMANCE` 中的 `Clocks Event Reasons` / `Clocks Throttle Reasons` 判断是否发生 Thermal/HW Slowdown。
   - 功耗：98%~102% 标满载运行 (`info`，不扣分)；仅超过设定上限 >102% 判 `warn`。
   - P-State：空闲 P8 属正常省电，只展示不参与评分。
4. **ECC 内存健康（4 象限分级）**：
   - `timeout 30 nvidia-smi -q -d ECC`，严格区分本次上电 (Volatile) 与终身累计 (Aggregate) 的 SBE/DBE：Volatile DBE > 0 判 `error`；Aggregate DBE > 0 标历史高风险 `warn`；Volatile SBE > 0 判 `warn`；仅 Aggregate SBE > 0 标历史记录提示 (`info`)，避免永久误报。
5. **Retired Pages 与 Ampere/Hopper Row Remapping（RMA 依据）**：
   - 执行 `timeout 30 nvidia-smi --query-gpu=index,pci.bus_id,retired_pages.pending --format=csv` 与 `timeout 30 nvidia-smi --query-remapped-rows=gpu_bus_id,remapped_rows.correctable,remapped_rows.uncorrectable,remapped_rows.pending,remapped_rows.failure --format=csv`（A100/H100/H200 的 `retired_pages` 恒为 `[N/A]` 必须看 Row Remapping；A10+R580 等返回 `[N/A]` 时回退解析 `timeout 30 nvidia-smi -q` 的 `Retired Pages` / `Remapped Rows` 段）。
   - `retired_pages.pending = Yes` 或 `remapped_rows.failure = Yes` 判 `error`（建议提 RMA）；`remapped_rows.pending = Yes` 判 `warn`（建议安排重启/GPU reset 后复验）。
6. **内核 Xid 取证与 PCI Bus 归属核对**：
   - `dmesg -T 2>/dev/null | grep -iE 'Xid|NVRM' | tail -n 100 || journalctl -k -n 100 --no-pager 2>/dev/null | grep -iE 'Xid|NVRM'`（无权限明确标 N/A）。
   - 致命硬件/送修级 (`error`)：Xid `48` (DBE)、`62` (微控制器)、`63/64` (页退休失败)、`79` (掉卡)、`94/95` (ECC) 及 Hopper/R580 新增 `119/120/144-150`（GSP/NVLink/C2C 致命故障）。
   - 关注级 (`warn`)：Xid `13`、`31`、`32`、`43`、`45`、`74` (NVLink)、`92` (HBM)。
   - 核对 PCI Bus 归属时**先归一化域与大小写**（如 `00000000:3B:00.0` ↔ `0000:3b:00.0`）；对不上任何 GPU 的事件（如 NVSwitch/PCIe 桥）单独列出，不得硬塞给某张卡。
7. **PCIe 链路能力、NVLink 带宽与 IB 网络**：
   - `timeout 30 nvidia-smi --query-gpu=index,pci.bus_id,pcie.link.gen.gpumax,pcie.link.gen.gpucurrent,pcie.link.gen.hostmax,pcie.link.width.max,pcie.link.width.current --format=csv`
   - 仅当宽度下降 (`width.current < width.max`) 或插槽受限 (`gpumax > hostmax`) 判 `warn`；空闲 `gpucurrent < gpumax` 为 ASPM 省电正常，绝不扣分。
   - NVLink：`timeout 30 nvidia-smi nvlink -s` 逐卡核查每条链路 GB/s（单条 lane 降速或 N/A 判 `warn`，多条/全部中断判 `error`；纯 PCIe 无 NVLink 卡标 `N/A` 不扣分）；`timeout 30 nvidia-smi topo -m` 忽略 ANSI 转义后汇总拓扑。
   - 若存在 RDMA/IB 网卡，顺检 `timeout 30 ibstat 2>/dev/null | grep -E 'CA |State:|Physical state:|Rate:' | head -n 40`。
8. **逐卡评分与覆盖率（7 项计分口径）**：
   - 7 项计分指标：①温度 ②功耗 ③ECC ④Retired Pages/Row Remapping ⑤内核 Xid ⑥PCIe 能力 ⑦NVLink 带宽（⑧P-State 仅展示不扣分）。
   - 每卡 100 分起算，`error` 扣 20、`warn` 扣 5（最低 0），整机健康分取最差卡。
   - **测不到不等于健康**：无任何有效判定项时健康分标 `N/A`（绝不判 100），并始终给出每卡「有效指标覆盖率 `x/7`」（无 NVLink 的 PCIe 卡满覆盖为 `6/7`）。"#,
    },
    BuiltinSpec {
        id: "builtin-disk-full",
        slug: "disk-full",
        name: "磁盘空间与 Inode 排查",
        name_en: "Disk Space & Inode Triage",
        description: "定位空间/Inode 耗尽、已删未释放句柄(lsof +L1)、大日志与容器存储占用",
        description_en: "Pinpoint full filesystems, inode exhaustion, deleted open files (lsof +L1), and large logs",
        category: SkillCategory::Troubleshooting,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["disk", "inode", "lsof", "storage", "full", "磁盘", "空间", "满", "日志"],
        risk_policy: SkillRisk::Readonly,
        save_report: false,
        prompt_template: r#"在主机 {{target}} ({{host}}) 上只读排查磁盘空间或 Inode 告急问题（严禁直接执行 `rm` 或清空文件）：
1. 检查各本地挂载点容量与 Inode：`timeout 10 df -hTl && timeout 10 df -i`（`-l` 避免故障 NFS 挂起），定位使用率 >=80% 的分区。
2. 排查已删除但仍被进程持有句柄的大文件：`timeout 15 lsof -nP +L1 2>/dev/null | head -n 40`（`-nP` 防 DNS 反查卡顿；无 lsof 时抽查 `/proc/*/fd` 指向 `(deleted)`）。
3. 对高水位挂载点执行单文件系统受限深度扫描：`timeout 30 du -xhd 2 <mount> 2>/dev/null | sort -rh | head -n 20`（避免跨扫 `/proc` `/sys` `/dev`）。
4. 检查高频膨胀源：`/var/log`、`journalctl --disk-usage 2>/dev/null`、`timeout 15 docker system df 2>/dev/null` 及容器 `*-json.log`。
5. 输出占用 Top 清单，区分可安全轮转/截断与需业务确认归档的数据，给出逐条待人工确认的清理建议命令。"#,
    },
    BuiltinSpec {
        id: "builtin-cpu-mem-diag",
        slug: "cpu-mem-diag",
        name: "CPU 飙高与内存 OOM 排查",
        name_en: "CPU Spike & Memory/OOM Triage",
        description: "分解 us/sy/wa/st、定位 Top 进程与线程、核查 OOM Killer 与内存结构",
        description_en: "Break down CPU saturation, top processes/threads, memory structure, and OOM killer logs",
        category: SkillCategory::Troubleshooting,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["cpu", "load", "memory", "oom", "swap", "leak", "内存", "泄漏", "负载"],
        risk_policy: SkillRisk::Readonly,
        save_report: false,
        prompt_template: r#"在主机 {{target}} ({{host}}) 上只读排查 CPU/Load 飙高、内存持续上涨或 OOM 问题：
1. CPU 与饱和度分解：`uptime && nproc && vmstat 1 3`（对比 Load 与核心数，区分 us/sy/wa/st 与 r 队列）。
2. 瞬时与累计 Top CPU 进程及热点线程：`top -b -n 1 -o %CPU 2>/dev/null | head -n 25`（瞬时热点）并结合 `ps -eo pid,ppid,user,pcpu,pmem,rss,stat,etime,comm --sort=-pcpu | head -n 20`（生命周期平均），必要时对热点 PID 查看线程分布。
3. 内存结构与 Swap：`free -h && head -n 30 /proc/meminfo`，明确区分 PageCache 正常缓存与 Anon/Slab 真实内存压力。
4. Top RSS 进程与 OOM 取证：`ps -eo pid,user,pmem,rss,vsz,comm --sort=-rss | head -n 20` 与 `dmesg -T 2>/dev/null | grep -iE 'killed process|out of memory|oom-killer' | tail -n 30 || journalctl -k -n 50 --no-pager 2>/dev/null | grep -iE 'killed process|out of memory|oom-killer'`。
5. 结合进程运行时（JVM/Go/Python/DB/异常脚本）给出根因分析、止血措施与深入 Profiling 建议。"#,
    },
    BuiltinSpec {
        id: "builtin-network-diag",
        slug: "network-diag",
        name: "网络与端口故障排查",
        name_en: "Network & Port Diagnostics",
        description: "检查监听冲突、TCP 状态堆积、丢包重传、DNS、路由与防火墙规则",
        description_en: "Diagnose listening ports, TCP state buildup, packet drops/retransmits, DNS, routes & firewall",
        category: SkillCategory::Troubleshooting,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["network", "tcp", "port", "dns", "firewall", "ss", "网络", "端口", "超时", "连通"],
        risk_policy: SkillRisk::Readonly,
        save_report: false,
        prompt_template: r#"在主机 {{target}} ({{host}}) 上执行只读网络、端口与连通性排查：
1. 监听端口与进程归属：`ss -tulpn 2>/dev/null || netstat -tulpn 2>/dev/null`。
2. TCP 状态分布与重传：`ss -s` 及 `ss -tan | awk 'NR>1{s[$1]++}END{for(k in s)print k,s[k]}'`（重点关注大量 CLOSE_WAIT、TIME_WAIT、SYN-RECV）。
3. 网卡丢包、错包与队列溢出：`ip -s link` 及 `nstat -az 2>/dev/null | grep -iE 'Retrans|Drop|Overflow|Listen' | head -n 25 || netstat -s 2>/dev/null | grep -iE 'retrans|drop|overflow|listen' | head -n 25`。
4. 路由、DNS 与防火墙只读状态：`ip route`、`cat /etc/resolv.conf`、只读检查 `ufw status` / `firewall-cmd --state` / `nft list ruleset` / `iptables -L -n 2>/dev/null | head -n 60`。
5. 若用户指定了目标地址或端口，做有界超时探测（`timeout 5` / `curl -Iv --max-time 5`）并定位故障层。"#,
    },
    BuiltinSpec {
        id: "builtin-service-logs",
        slug: "service-logs",
        name: "服务崩溃与日志排错",
        name_en: "Service Crash & Log Triage",
        description: "识别 systemd/Docker/Nginx/PM2 异常服务，拉取有界日志与退出码并定位根因",
        description_en: "Inspect failed services, exit codes, bounded logs, and config syntax to find first root error",
        category: SkillCategory::Troubleshooting,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["service", "systemd", "nginx", "logs", "crash", "pm2", "服务", "崩溃", "日志", "报错"],
        risk_policy: SkillRisk::Readonly,
        save_report: false,
        prompt_template: r#"在主机 {{target}} ({{host}}) 上只读排查服务崩溃、反复重启或错误率升高（不重启服务、不修改配置）：
1. 识别异常单元与容器：`systemctl --failed --no-pager 2>/dev/null` 与 `docker ps -a --filter 'status=exited' --filter 'status=restarting' 2>/dev/null`。
2. 针对目标或异常服务，提取退出码与重启次数（区分 OOM 137、SIGSEGV 139、配置错误），并用有界命令读取日志：`journalctl -u <svc> -n 200 --no-pager` 或 `docker logs --tail 200 <container>`。
3. 如涉及 Nginx/HAProxy/Caddy，运行只读配置语法校验（如 `nginx -t`）。
4. 过滤次生报错，锁定首个根因错误、时间点与修复验证步骤。"#,
    },
    BuiltinSpec {
        id: "builtin-docker-health",
        slug: "docker-health",
        name: "Docker 容器宿主机巡检",
        name_en: "Docker Host & Container Inspection",
        description: "检查守护进程、异常重启/OOM 容器、资源快照、镜像/卷/BuildCache 与超大容器日志",
        description_en: "Inspect Docker daemon, restarting/OOM containers, stats snapshot, disk usage & oversized logs",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["docker", "container", "compose", "容器", "镜像", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"在宿主机 {{target}} ({{host}}) 上执行 Docker 环境只读健康巡检（所有 docker 命令均带 `timeout 15` 防止 daemon 无响应挂死）：
1. 守护进程与版本：`timeout 15 docker info --format '{{.ServerVersion}} | Running: {{.ContainersRunning}}/{{.Containers}} | Driver: {{.Driver}}'`。
2. 异常与高频重启容器：`timeout 15 docker ps -a --format 'table {{.Names}}\t{{.Status}}\t{{.RunningFor}}'`，检查重启次数高或 OOMKilled 的容器。
3. 资源快照：`timeout 15 docker stats --no-stream --format 'table {{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}\t{{.PIDs}}'`。
4. 存储与日志膨胀：`timeout 15 docker system df` 并检查容器 json-file 日志体积。
5. 输出健康评分、异常容器列表与安全优化建议（如日志轮转上限）。"#,
    },
    BuiltinSpec {
        id: "builtin-k8s-triage",
        slug: "k8s-triage",
        name: "Kubernetes 异常分诊",
        name_en: "Kubernetes Pod & Node Triage",
        description: "沿 Nodes → 异常 Pod → Describe → Events → Previous Logs 链路定位异常根因",
        description_en: "Triage NotReady nodes and CrashLoopBackOff/OOMKilled/Pending pods via kubectl",
        category: SkillCategory::Troubleshooting,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["k8s", "kubernetes", "kubectl", "pod", "crashloop", "oom", "容器云"],
        risk_policy: SkillRisk::Readonly,
        save_report: false,
        prompt_template: r#"在节点 {{target}} ({{host}}) 上使用 kubectl 执行只读集群与 Pod 异常分诊：
1. 节点状态：`kubectl get nodes -o wide`，识别 NotReady / DiskPressure / MemoryPressure 节点。
2. 筛查异常 Pod（切勿仅用 `status.phase!=Running`，否则会漏掉 `CrashLoopBackOff`/`OOMKilled`/`0/1 Ready` 等 phase 仍为 Running 的异常 Pod）：`kubectl get pods -A --no-headers | awk '$3 !~ /^([0-9]+)\/\1$/ || $4 !~ /^(Running|Completed)$/ || $5+0 > 0' | head -n 50`。
3. 针对目标或最严重异常 Pod，依次执行 `kubectl describe pod`、近期 Warning Events（`kubectl get events -n <ns> --field-selector type=Warning --sort-by='.metadata.creationTimestamp' | tail -n 30`）与有界日志（`--tail=200` 及崩溃前的 `--previous`）。
4. 区分镜像拉取、调度/配额、探针、OOMKilled、配置缺失或应用崩溃并给出修复建议。"#,
    },

    // =========================================================================
    // 二、安全、备份、变更与复盘（5 个 · SSH / 通用）
    // =========================================================================
    BuiltinSpec {
        id: "builtin-ssl-cert-check",
        slug: "ssl-cert-check",
        name: "SSL/TLS 证书过期巡检",
        name_en: "SSL/TLS Certificate Expiry Audit",
        description: "扫描本机代理证书或指定域名剩余天数，<=7 天严重、<=30 天警告",
        description_en: "Audit local proxy certificates or target domains for upcoming TLS expiry",
        category: SkillCategory::Security,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["ssl", "tls", "https", "cert", "nginx", "证书", "过期", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"在主机 {{target}} ({{host}}) 上执行 SSL/TLS 证书有效期只读巡检（**严禁使用 `cat`/`head`/`grep` 直接读取或打印 `.key` 与 `.pem` 文件原始内容**，因为 HAProxy 等合并 `.pem` 文件可能同时包含私钥；仅允许通过 `openssl x509 -noout` 解析公钥元信息）：
1. 扫描本机 Nginx / Caddy / HAProxy / Let's Encrypt 配置中引用的证书文件路径。
2. 使用 `openssl x509 -noout -subject -issuer -dates -in <cert>` 提取到期时间，对照当前日期 {{date}} 计算剩余天数。
3. 若用户指定了线上域名，执行 `echo | timeout 8 openssl s_client -servername <domain> -connect <domain>:443 2>/dev/null | openssl x509 -noout -subject -issuer -dates`。
4. 按剩余天数分级汇总：已过期或 <=7 天（严重）、<=30 天（警告）、>30 天（正常），并列出续期检查项。"#,
    },
    BuiltinSpec {
        id: "builtin-linux-security",
        slug: "linux-security",
        name: "Linux 安全基线巡检",
        name_en: "Linux Security Baseline Audit",
        description: "只读核查 SSH 加固、暴力破解、特权账号、异常外联与可疑持久化项",
        description_en: "Read-only audit of SSH hardening, brute-force logs, privileged accounts, crontabs & sockets",
        category: SkillCategory::Security,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["security", "audit", "ssh", "crontab", "baseline", "安全", "基线", "入侵", "加固"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对主机 {{target}} ({{host}}) 执行只读安全基线与入侵痕迹巡检（**严禁读取或输出私钥、`/etc/shadow` 哈希或明文凭据**）：
1. SSH 加固核查：优先使用 `sshd -T 2>/dev/null | grep -iE '^(permitrootlogin|passwordauthentication|port|maxauthtries|pubkeyauthentication) '`（涵盖 `sshd_config.d/*.conf` 生效配置；无权限时回退查看 `/etc/ssh/sshd_config` 与 `/etc/ssh/sshd_config.d/*.conf`）。
2. 登录与暴破审计：`last -n 15`、`lastb -n 20 2>/dev/null` 与有界日志分析（`journalctl -u ssh -u sshd --since "24 hours ago" -n 500 --no-pager 2>/dev/null` 或 `tail -n 2000 /var/log/auth.log /var/log/secure 2>/dev/null` 统计高频失败 IP）。
3. 特权账号与提权：检查 UID=0 账号（`awk -F: '$3==0{print $1}' /etc/passwd`）及非标准 sudo 规则。
4. 持久化与异常外联：检查 root/系统 Crontab、`/etc/cron*`、近期异常 systemd 服务及对外 TCP 连接（`ss -tunp`）。
5. 输出高/中/低风险清单与逐项加固建议。"#,
    },
    BuiltinSpec {
        id: "builtin-backup-verify",
        slug: "backup-verify",
        name: "备份有效性核查",
        name_en: "Backup Integrity & RPO Verification",
        description: "校验最新备份时间(RPO)、体积异常归零/骤降、归档完整性与备份日志",
        description_en: "Verify latest backup freshness (RPO), file size anomalies, archive headers & backup logs",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Ssh,
        engines: &[],
        tags: &["backup", "rpo", "dump", "archive", "备份", "校验", "恢复"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"在主机 {{target}} ({{host}}) 上只读核查备份有效性：
1. 定位备份目录（结合用户指定路径、常见路径 `/backup` `/data/backup` 或 crontab 中的备份脚本路径）。
2. 检查最新备份时间戳（对比 {{date}} 判断 RPO 是否超期）及最近 7 次备份体积变化（识别归零或骤降 >50% 异常）。
3. 按文件大小分级执行有界只读校验（绝不解压占满磁盘）：小于 1GB 的归档可用 `timeout 30 gzip -t <file>` 校验完整性；大于等于 1GB 的大备份**切勿整包 `gzip -t`**，改用 `.sha256` 校验和、`gzip -l <file>`、`timeout 15 bash -c 'tar -tzf <file> | head -n 10'` 或 `timeout 15 bash -c 'pg_restore -l <file> | head -n 10'` 做轻量头校验。
4. 检查备份任务日志中的报错，给出「有效 / 风险 / 失效」判定与改进项。"#,
    },
    BuiltinSpec {
        id: "builtin-change-snapshot",
        slug: "change-snapshot",
        name: "变更基线快照与验收",
        name_en: "Change Baseline Snapshot & Verification",
        description: "变更前采集核心指标基线落盘；变更后读入基线逐项比对 Diff 确认无回归",
        description_en: "Capture pre-change operational baseline and diff against post-change metrics",
        category: SkillCategory::ChangeReview,
        target_kind: SkillTargetKind::Any,
        engines: &[],
        tags: &["change", "release", "baseline", "diff", "verify", "发布", "变更", "基线", "验收"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对目标 {{target}} ({{engine}}) 执行发布/升级前基线快照或变更后验收对比（严格只读）：
- **变更前快照（默认）**：采集当前关键运行指标（SSH：关键服务状态、监听端口、CPU/Mem/Disk、近期错误日志量、核心配置哈希；DB：活跃连接、慢查询/异常节点、关键对象状态），保存基线至工作区。
- **变更后验收**：若用户指定验收或提供基线路径，优先用 `local_read_file` 读取变更前基线，重新采集同口径指标并输出逐项 Diff 表（新增告警、服务退化、端口或配置漂移），给出「验收通过 / 需关注回滚」结论。"#,
    },
    BuiltinSpec {
        id: "builtin-postmortem",
        slug: "postmortem",
        name: "故障复盘报告生成",
        name_en: "Incident Postmortem Generator",
        description: "基于当前排查证据整理无指责 Postmortem 并保存至工作区",
        description_en: "Compile a blameless postmortem from observed troubleshooting evidence",
        category: SkillCategory::Report,
        target_kind: SkillTargetKind::Any,
        engines: &[],
        tags: &["postmortem", "rca", "incident", "report", "复盘", "事故", "报告"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"基于当前会话针对 {{target}} 的真实排查过程与已观测证据（严禁编造未观测的时间戳、指标或日志），生成标准无指责故障复盘报告（Blameless Postmortem）：
1. **事件概览**：目标系统、故障级别、影响面与持续时长（缺失项标明待补充）。
2. **时间线（Timeline）**：按时间顺序梳理发现、定位、止血与恢复节点及对应证据。
3. **根因分析（5-Whys）**：区分直接诱因与底层系统/流程脆弱点。
4. **有效做法与待改进点**。
5. **改进项（Action Items）**：拆分为短期止血、监控告警补齐、架构/SOP 加固并标注建议优先级（P0/P1/P2）。"#,
    },

    // =========================================================================
    // 三、全引擎数据库巡检与排障（12 个 · DB）
    // =========================================================================
    BuiltinSpec {
        id: "builtin-gp-health",
        slug: "gp-health",
        name: "Greenplum (GP) 集群巡检",
        name_en: "Greenplum (GP) Cluster Inspection",
        description: "Segment 状态与主备切换、数据倾斜、表/目录膨胀、Workfile Spill、资源组与 XID",
        description_en: "Inspect GP segment health/failover, data skew, bloat, workfile spill, resource groups & XID",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["greenplum", "postgres"],
        tags: &["gp", "greenplum", "mpp", "segment", "skew", "spill", "bloat", "倾斜", "巡检", "排障"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 Greenplum (GP) 数据库 {{target}} 执行 MPP 集群只读巡检与排障（所有 SQL 直接面向查询控制台执行，禁止 CLI 包装；如无 `gp_toolkit` 访问权限，明确标注受限项为 `N/A`）：

1. **版本识别与 Segment 节点状态（最高优先级）**：
   - 先执行 `SELECT version();` 核验是否为 Greenplum（若返回普通 PostgreSQL / openGauss，直接提示用户改用 `/pg-health` 并停止执行 `gp_*` 专有视图）。
   - `SELECT dbid, content, role, preferred_role, mode, status, hostname, port FROM gp_segment_configuration WHERE status <> 'u' OR role <> preferred_role OR mode NOT IN ('s', 'n') ORDER BY content, dbid;`（同时统计总节点数、Mirror 配置情况与异常节点数：无 Mirror 集群 `mode = 'n'` 仅标 `info` 不误报；`status <> 'u'` 或主备角色切换/重同步 `mode IN ('r','c')` 判严重/警告）。
   - 近期变更历史：`SELECT * FROM gp_configuration_history ORDER BY time DESC LIMIT 20;`
2. **并发活动、锁阻塞与长查询**：
   - 检查 `pg_stat_activity` 按状态分布与长耗时查询；检查 `pg_locks` 阻塞链（GP7 可用 `pg_blocking_pids(pid)`；**GP6 内核基于 PG 9.4 无 `pg_blocking_pids()`**，改用 `pg_locks` 自连接定位等待与持有锁会话）。
3. **Workfile (Spill) 落盘与资源组/队列**：
   - `SELECT * FROM gp_toolkit.gp_workfile_usage_per_segment ORDER BY size DESC LIMIT 20;`
   - `SELECT * FROM gp_toolkit.gp_workfile_usage_per_query ORDER BY size DESC LIMIT 15;`
   - 检查 `gp_toolkit.gp_resgroup_status`（GP6/GP7）或 `gp_toolkit.gp_resqueue_status` 排队等待情况。
4. **Top 大表、数据分布倾斜（Skew）与统计信息缺失**：
   - **禁止默认全库扫描 `gp_toolkit.gp_skew_coefficients`**（该视图会全表扫描库内所有表，极易压垮生产集群）。改为先查 Top 20 大表：`SELECT sotdschemaname, sotdtablename, pg_size_pretty(sotdsize) AS size FROM gp_toolkit.gp_size_of_table_disk ORDER BY sotdsize DESC LIMIT 20;`，再针对核心大表抽样核查分布均匀度：`SELECT gp_segment_id, count(*) AS rows FROM <schema>.<table> GROUP BY 1 ORDER BY 1;`。
   - `SELECT * FROM gp_toolkit.gp_stats_missing LIMIT 20;`
5. **表膨胀、系统目录膨胀与 XID 回卷**：
   - `SELECT bdinspname, bdirelname, bdirelpages, bdiexppages, (bdirelpages - bdiexppages) AS wasted_pages, bdidiag FROM gp_toolkit.gp_bloat_diag ORDER BY (bdirelpages - bdiexppages) DESC LIMIT 20;`
   - 系统目录膨胀核查：`SELECT relname, pg_size_pretty(pg_total_relation_size(oid)) AS total_size FROM pg_class WHERE relnamespace = 'pg_catalog'::regnamespace AND relname IN ('pg_class','pg_attribute','pg_depend','pg_statistic') ORDER BY pg_total_relation_size(oid) DESC;`
   - `SELECT datname, age(datfrozenxid) FROM pg_database ORDER BY 2 DESC;`（>10 亿警告，>15 亿严重）。
6. 如发现节点掉盘或同步异常，在报告的 **SSH 运维指引**（非 SQL 控制台）中补充 Coordinator 节点只读命令 `gpstate -e` / `gpstate -s`。"#,
    },
    BuiltinSpec {
        id: "builtin-starrocks-health",
        slug: "starrocks-health",
        name: "StarRocks 集群巡检",
        name_en: "StarRocks Cluster Inspection",
        description: "FE/BE/CN 存活与资源水位、副本/Tablet 倾斜、Compaction 分数、导入/MV 失败与慢查询",
        description_en: "Inspect StarRocks FE/BE/CN nodes, replica/tablet balance, compactions, loads/MVs & queries",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["starrocks", "doris", "selectdb"],
        tags: &["starrocks", "sr", "doris", "selectdb", "olap", "fe", "be", "cn", "tablet", "compaction", "巡检", "排障"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 {{target}} ({{engine}}) 实时分析集群执行只读健康巡检与排障（语句直接面向 MySQL 协议控制台执行；先结合 {{engine}} 与 `SELECT current_version();` / `SHOW VARIABLES LIKE 'version_comment';` 区分 **StarRocks** 与 **Apache Doris / SelectDB** 语法差异）：

1. **FE / BE / CN 节点存活与水位**：
   - `SHOW FRONTENDS;`（检查 Alive、Role、IsMaster、ReplayedJournalId 同步延迟、ErrMsg）
   - `SHOW BACKENDS;`（检查 Alive、SystemDecommissioned、MemUsedPct、MaxDiskUsedPct、TabletNum 均衡度、ErrMsg）
   - 仅 StarRocks 存算分离集群补查 `SHOW COMPUTE NODES;`（Doris/SelectDB 跳过此语句）。
2. **副本与 Tablet 健康**：
   - `SHOW PROC '/statistic';`（检查 UnhealthyTabletNum、InconsistentTabletNum、TotalTabletNum）与 `SHOW PROC '/cluster_balance';` / `SHOW PROC '/cluster_balance/pending_tablets';`（注：`SHOW PROC` 需 `ADMIN`/`OPERATE` 权限，若报权限不足明确标 `N/A` 切勿编造）。
3. **Compaction 积压与 -235 风险**：
   - StarRocks 存算一体：`SELECT * FROM information_schema.be_compactions ORDER BY candidates_num DESC LIMIT 20;`；StarRocks 存算分离查 `information_schema.be_cloud_native_compactions` 或 `SHOW PROC '/compactions';`。
   - Apache Doris / SelectDB 跳过 `be_compactions`，改查 `SHOW PROC '/compactions';` 或在报告中提示通过 BE HTTP `/api/compaction/show` 核查高分片版本数（防 `-235 Too many versions`）。
4. **导入、Routine Load、物化视图与 Schema Change**：
   - StarRocks：`SELECT * FROM information_schema.loads WHERE STATE IN ('CANCELLED','PENDING') ORDER BY CREATE_TIME DESC LIMIT 20;`、`SHOW ALL ROUTINE LOAD WHERE STATE = 'PAUSED';`、`SELECT * FROM information_schema.task_runs WHERE STATE = 'FAILED' ORDER BY CREATE_TIME DESC LIMIT 20;`。
   - Doris / SelectDB 或未选中默认库时，显式带 `FROM <db>`：`SHOW LOAD FROM <db> ORDER BY CreateTime DESC LIMIT 20;`、`SHOW ROUTINE LOAD FROM <db>;`、`SHOW ALTER TABLE COLUMN FROM <db>;` / `SHOW ALTER TABLE ROLLUP FROM <db>;`。
5. **当前查询负载与倾斜分析**：
   - `SHOW PROCESSLIST;` 识别长查询与并发热点，结合分区/分桶统计给出治理建议。"#,
    },
    BuiltinSpec {
        id: "builtin-dameng-health",
        slug: "dameng-health",
        name: "达梦（DM8）数据库巡检",
        name_en: "Dameng (DM8) Database Inspection",
        description: "实例与 License 到期预警、会话水位、锁等待/死锁、表空间自动扩展、内存池、归档与慢 SQL",
        description_en: "Inspect DM8 instance, License expiry, sessions, locks/deadlocks, tablespaces, pools & slow SQL",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["dameng"],
        tags: &["dm", "dm8", "dameng", "达梦", "国产数据库", "license", "巡检", "排障"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对达梦 DM8 数据库 {{target}} 执行只读健康巡检与排障（使用达梦原生 SQL 与动态性能视图，禁止 CLI 包装；若因非 DBA 账号无法访问 `DBA_`/`V$` 视图，明确标注受限项为 `N/A`）：

1. **实例状态、版本与 License 授权到期（高发生产风险）**：
   - `SELECT NAME, INSTANCE_NAME, STATUS$, MODE$, START_TIME, HOST_NAME FROM V$INSTANCE;`
   - `SELECT * FROM V$VERSION;`
   - `SELECT EXPIRED_DATE, AUTHORIZED_CUSTOMER, SERIES_NO, SERVER_TYPE FROM V$LICENSE;`（注：`EXPIRED_DATE IS NULL` 代表永久正式授权属正常；非空且距到期 <=30 天严重预警、<=90 天警告）。
2. **会话连接水位与核心监控参数**：
   - `SELECT STATE, COUNT(*) AS CNT FROM V$SESSIONS GROUP BY STATE;`
   - `SELECT PARA_NAME, PARA_VALUE FROM V$DM_INI WHERE PARA_NAME IN ('MAX_SESSIONS','MEMORY_TARGET','BUFFER','WORKER_THREADS','COMPATIBLE_MODE','ENABLE_MONITOR','MONITOR_TIME');`（若 `ENABLE_MONITOR = 0`，提示慢 SQL 视图可能无记录）。
3. **锁等待阻塞链、死锁与长未提交事务**：
   - `SELECT w.ID AS WAIT_TRX, w.WAIT_FOR_ID AS BLOCK_TRX, w.WAIT_TIME, s1.SESS_ID AS WAIT_SESS, SUBSTR(s1.SQL_TEXT, 1, 200) AS WAIT_SQL, s2.SESS_ID AS BLOCK_SESS, SUBSTR(s2.SQL_TEXT, 1, 200) AS BLOCK_SQL FROM V$TRXWAIT w LEFT JOIN V$SESSIONS s1 ON w.ID = s1.TRX_ID LEFT JOIN V$SESSIONS s2 ON w.WAIT_FOR_ID = s2.TRX_ID ORDER BY w.WAIT_TIME DESC LIMIT 50;`
   - `SELECT * FROM V$DEADLOCK_HISTORY ORDER BY HAPPEN_TIME DESC LIMIT 20;`
   - 检查 `V$SESSIONS` 与 `V$TRX` 中长时间未提交事务（加 `LIMIT 30`）。
4. **表空间与数据/临时文件水位（含自动扩展上限）**：
   - 关联 `DBA_TABLESPACES`、`DBA_DATA_FILES`、`DBA_FREE_SPACE` 检查 `MAIN` / `ROLL` / 业务表空间相对 `MAXBYTES` 水位，并**额外查询 `DBA_TEMP_FILES`（或 `V$TABLESPACE` + `V$DATAFILE`）** 确保不漏掉 `TEMP` 临时表空间。
5. **缓冲池命中率、内存池与归档**：
   - 按池名汇总避免多块拆分刷屏：`SELECT NAME, SUM(N_PAGES) AS TOTAL_PAGES, SUM(FREE) AS FREE_PAGES, ROUND(AVG(RAT_HIT) * 100, 2) AS AVG_HIT_PCT FROM V$BUFFERPOOL GROUP BY NAME;`
   - `SELECT NAME, ROUND(TOTAL_SIZE/1024.0/1024, 1) AS TOTAL_MB, ROUND(RESERVED_SIZE/1024.0/1024, 1) AS USED_MB FROM V$MEM_POOL ORDER BY TOTAL_SIZE DESC LIMIT 15;`
   - `SELECT ARCH_MODE FROM V$DATABASE;`、`SELECT * FROM V$ARCH_STATUS;`、`SELECT * FROM V$RLOG;`
6. **慢 SQL 与主备数据守护（DW）**：
   - 同时核查近期长耗时 `V$LONG_EXEC_SQLS` 与历史 Top 慢 SQL：`SELECT EXEC_TIME, FINISH_TIME, SESS_ID, SUBSTR(SQL_TEXT, 1, 200) AS SQL_TEXT FROM V$SYSTEM_LONG_EXEC_SQLS ORDER BY EXEC_TIME DESC LIMIT 15;`
   - 如启用数据守护（DW），主库查 `V$ARCH_SEND_INFO`、备库查 `V$RAPPLY_STAT` 核验同步延迟。"#,
    },
    BuiltinSpec {
        id: "builtin-oracle-health",
        slug: "oracle-health",
        name: "Oracle 数据库巡检",
        name_en: "Oracle Database Inspection",
        description: "实例/PDB/归档、表空间与 FRA 闪回区、进程上限、阻塞链、Top 等待、无效对象与 RMAN",
        description_en: "Inspect Oracle instance/PDB, tablespaces & FRA, resource limits, locks, top waits, DG & RMAN",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["oracle", "oceanbase-oracle"],
        tags: &["oracle", "ora", "pdb", "fra", "rman", "dataguard", "awr", "巡检", "排障"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 Oracle 兼容数据库 {{target}} ({{engine}}) 执行只读 DBA 巡检与排障（如部分 `DBA_`/`V$` 视图因权限受限无法访问，明确标注受限项为 `N/A`，绝不编造数据；所有分页使用 11g/12c/19c 通用的 `ROWNUM` 子查询）：

- **若 `{{engine}}` 为 `oceanbase-oracle`（OceanBase Oracle 模式）**：跳过 Oracle 专有 `V$PDBS`/`V$RECOVERY_FILE_DEST`/`V$RMAN_*`，改用 OceanBase 视图巡检租户状态（`DBA_OB_TENANTS`）、活跃会话与锁等待（`GV$OB_SESSION`、`GV$OB_LOCKS`）及慢 SQL（`GV$OB_SQL_AUDIT` 限最近时间窗与 `ROWNUM <= 20`）。
- **标准 Oracle 实例（11g / 12c / 19c / 21c+）**：
1. **实例、数据库模式与 PDB**：
   - `SELECT INSTANCE_NAME, HOST_NAME, VERSION, STATUS, STARTUP_TIME FROM V$INSTANCE;`
   - `SELECT NAME, OPEN_MODE, LOG_MODE, DATABASE_ROLE, FORCE_LOGGING FROM V$DATABASE;`
   - 仅 12c+ CDB 环境补查 `SELECT NAME, OPEN_MODE, RESTRICTED FROM V$PDBS;`
2. **表空间（按实际 BLOCK_SIZE 计算）与 FRA 闪回恢复区水位**：
   - `SELECT m.TABLESPACE_NAME, ROUND(m.USED_PERCENT, 2) AS USED_PCT, ROUND(m.USED_SPACE * t.BLOCK_SIZE / 1024 / 1024, 1) AS USED_MB, ROUND(m.TABLESPACE_SIZE * t.BLOCK_SIZE / 1024 / 1024, 1) AS MAX_MB FROM DBA_TABLESPACE_USAGE_METRICS m JOIN DBA_TABLESPACES t ON m.TABLESPACE_NAME = t.TABLESPACE_NAME ORDER BY m.USED_PERCENT DESC;`（>=85% 警告，>=92% 严重）
   - `SELECT NAME, ROUND(SPACE_LIMIT/1024/1024/1024,2) AS LIMIT_GB, ROUND(SPACE_USED/1024/1024/1024,2) AS USED_GB, ROUND(SPACE_RECLAIMABLE/1024/1024/1024,2) AS RECLAIM_GB FROM V$RECOVERY_FILE_DEST;`（防 FRA 满导致归档挂起）
3. **资源上限与会话阻塞链（防 ORA-00020）**：
   - `SELECT RESOURCE_NAME, CURRENT_UTILIZATION, MAX_UTILIZATION, LIMIT_VALUE FROM V$RESOURCE_LIMIT WHERE RESOURCE_NAME IN ('processes','sessions','transactions');`
   - `SELECT * FROM (SELECT SID, SERIAL#, USERNAME, STATUS, STATE, LAST_CALL_ET, BLOCKING_SESSION, EVENT, SECONDS_IN_WAIT, SQL_ID FROM V$SESSION WHERE BLOCKING_SESSION IS NOT NULL OR (STATUS='ACTIVE' AND TYPE='USER') ORDER BY LAST_CALL_ET DESC) WHERE ROWNUM <= 50;`
4. **Top 非空闲等待事件与 Top 慢 SQL（优先轻量 `V$SQLSTATS` 减少共享池 Latch 争用）**：
   - `SELECT * FROM (SELECT EVENT, WAIT_CLASS, TOTAL_WAITS, ROUND(TIME_WAITED_MICRO/1e6,2) AS WAIT_SEC FROM V$SYSTEM_EVENT WHERE WAIT_CLASS <> 'Idle' ORDER BY TIME_WAITED_MICRO DESC) WHERE ROWNUM <= 15;`
   - `SELECT * FROM (SELECT SQL_ID, EXECUTIONS, ROUND(ELAPSED_TIME/1e6,2) AS ELAPSED_S, ROUND(CPU_TIME/1e6,2) AS CPU_S, BUFFER_GETS, DISK_READS, SUBSTR(SQL_TEXT,1,160) AS SQL_TEXT FROM V$SQLSTATS ORDER BY ELAPSED_TIME DESC) WHERE ROWNUM <= 15;`
5. **无效对象、业务临期账号、Data Guard 与 RMAN**：
   - `SELECT OWNER, OBJECT_TYPE, COUNT(*) AS CNT FROM DBA_OBJECTS WHERE STATUS='INVALID' GROUP BY OWNER, OBJECT_TYPE;`
   - `SELECT USERNAME, ACCOUNT_STATUS, EXPIRY_DATE FROM DBA_USERS WHERE (ACCOUNT_STATUS <> 'OPEN' OR EXPIRY_DATE < SYSDATE + 30) AND USERNAME NOT IN ('SYS','SYSTEM','OUTLN','DBSNMP','XDB')`（12c+ 优先叠加 `AND ORACLE_MAINTAINED = 'N'` 过滤内置账号）。
   - 如启用 DG/RMAN，查 `V$DATAGUARD_STATS` 与 `SELECT SESSION_KEY, INPUT_TYPE, STATUS, START_TIME, END_TIME, TIME_TAKEN_DISPLAY FROM V$RMAN_BACKUP_JOB_DETAILS WHERE START_TIME >= SYSDATE - 7 ORDER BY START_TIME DESC;`。"#,
    },
    BuiltinSpec {
        id: "builtin-mysql-health",
        slug: "mysql-health",
        name: "MySQL / MariaDB 健康巡检",
        name_en: "MySQL / MariaDB Health Inspection",
        description: "连接水位、InnoDB 缓冲池命中率、长事务/锁等待、主从延迟、慢查询摘要与自增水位",
        description_en: "Inspect MySQL connections, InnoDB hit ratio, locks/trx, replication lag, slow digests & auto-inc",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["mysql", "mariadb", "tidb", "polardb", "greatsql", "tdsql", "goldendb", "oceanbase"],
        tags: &["mysql", "mariadb", "innodb", "tidb", "polardb", "主从", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 MySQL 兼容数据库 {{target}} ({{engine}}) 执行只读健康巡检（若 `{{engine}}` 为分布式非 InnoDB 引擎：`tidb` 改查 `information_schema.cluster_info`/`tikv_region_status` 与 `CLUSTER_PROCESSLIST`，`oceanbase` 改查 `oceanbase.GV$OB_SERVERS`/`GV$OB_SESSION`，跳过不适用的 InnoDB/主从命令）：
1. 版本、Uptime 与连接水位（`Threads_connected / max_connections`、`Threads_running`、`Aborted_connects`）。
2. InnoDB 缓冲池命中率、脏页占比与行锁争用（`Innodb_buffer_pool_read_requests` vs `reads`、`Innodb_row_lock_waits`）。
3. 活跃长事务与锁等待：`information_schema.innodb_trx`、`performance_schema.data_lock_waits`（MySQL 5.7 / MariaDB 自动降级 `information_schema.innodb_lock_waits`）、`SHOW PROCESSLIST`。
4. 主从复制延迟：`SHOW REPLICA STATUS`（MySQL <=8.0.21 / MariaDB 降级 `SHOW SLAVE STATUS`），核查 IO/SQL 线程与延迟秒数。
5. Top 20 大表、冗余索引及自增主键水位（>70% 预警；查询 `information_schema.TABLES` 时必须过滤系统库 `TABLE_SCHEMA NOT IN ('mysql','information_schema','performance_schema','sys')` 并加 `LIMIT 20`）；如启用 `performance_schema.events_statements_summary_by_digest` 提取 Top 慢 SQL 摘要。"#,
    },
    BuiltinSpec {
        id: "builtin-pg-health",
        slug: "pg-health",
        name: "PostgreSQL 健康巡检",
        name_en: "PostgreSQL Health Inspection",
        description: "连接与空闲事务、缓存命中率、XID 回卷年龄、死元组/Autovacuum、锁链、冗余索引与复制槽",
        description_en: "Inspect PG connections, cache hit ratio, XID wraparound, dead tuples/vacuum, locks & slots",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["postgres", "opengauss", "gaussdb", "kingbase", "vastbase", "highgo", "cockroachdb"],
        tags: &["pg", "postgres", "postgresql", "opengauss", "kingbase", "vacuum", "xid", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 PostgreSQL 兼容数据库 {{target}} ({{engine}}) 执行只读健康巡检（参考 postgres-mcp 与 supabase-postgres-best-practices；若 `{{engine}}` 为 `cockroachdb` 跳过 XID/Autovacuum 项改查 `crdb_internal` 集群节点与副本健康）：
1. 连接池水位与 `idle in transaction` 长事务统计（`pg_stat_activity` vs `max_connections`）。
2. 缓存命中率：`ROUND(100.0 * sum(blks_hit) / NULLIF(sum(blks_hit + blks_read), 0), 2)`（<99% 需关注）与事务回滚率（同样用 `NULLIF` 防除零）。
3. **XID 事务 ID 回卷风险**：`SELECT datname, age(datfrozenxid) FROM pg_database ORDER BY 2 DESC;`（>10 亿告警，>15 亿严重）。
4. 表膨胀、死元组（`n_dead_tup`）与 Autovacuum 积压，Top 20 大表。
5. 锁阻塞链（`pg_blocking_pids`）、无效与未使用索引（排查未使用索引时**必须排除主键与唯一约束索引** `indisprimary = false AND indisunique = false AND idx_scan = 0`，避免误删唯一索引）。
6. 复制与 WAL 积压：先查 `SELECT pg_is_in_recovery();`，主库查 `pg_replication_slots`（排查 inactive 槽位）与 `pg_stat_replication`，备库查 `pg_last_wal_replay_lsn()` / 回放延迟；若启用 `pg_stat_statements` 提取 Top 慢 SQL（注意 PG 13+ 用 `total_exec_time`，PG <=12 用 `total_time`）。"#,
    },
    BuiltinSpec {
        id: "builtin-db-lock-slow",
        slug: "db-lock-slow",
        name: "锁阻塞与慢查询急救",
        name_en: "Lock Blocking & Slow Query Triage",
        description: "定位源头阻塞会话树与 Top 慢 SQL，用 EXPLAIN 诊断并给出索引与安全终止建议",
        description_en: "Trace root blocking sessions and diagnose slow queries via EXPLAIN across SQL engines",
        category: SkillCategory::Troubleshooting,
        target_kind: SkillTargetKind::Db,
        engines: &[],
        tags: &["lock", "deadlock", "slow", "explain", "sql", "锁", "阻塞", "慢查询", "卡死"],
        risk_policy: SkillRisk::ReadonlyPreferred,
        save_report: false,
        prompt_template: r#"针对当前数据库 {{target}} ({{engine}}) 执行锁阻塞与慢查询急救排查：
1. 按 {{engine}} 真实方言定位当前活跃请求与阻塞/慢查询来源：
   - 关系型/OLAP（MySQL / PostgreSQL / Greenplum / 达梦 DM8 / Oracle / StarRocks / SQL Server / ClickHouse）：输出活跃会话与**源头阻塞树（Root Blocker）**查询 SQL 并分析阻塞关系。
   - 非关系型引擎：Redis 使用 `SLOWLOG GET 20` / `CLIENT LIST`；Elasticsearch 使用 `GET /_tasks?actions=*search*,*reindex*`；MongoDB 在 Catio 控制台使用 `aggregate([{"$indexStats": {}}])` 与 `getIndexes()` 审查索引覆盖（不做 SQL `EXPLAIN`）。
2. 对 SQL Top 慢查询或用户提供的语句，**仅使用静态 `EXPLAIN` / `EXPLAIN PLAN FOR`，严禁执行 `EXPLAIN ANALYZE`**（会真正执行 SQL 并在 DML 上造成数据修改或再次压垮线上库），重点诊断全表扫描、隐式类型转换、排序/哈希落盘、统计信息过期或分布倾斜。
3. 输出根因结论、改写 SQL 与索引建议；如需止血终止阻塞会话，仅给出待人工二次确认的语句（绝不自动 kill）。"#,
    },
    BuiltinSpec {
        id: "builtin-ddl-review",
        slug: "ddl-review",
        name: "DDL / SQL 上线前评审",
        name_en: "Pre-Release DDL & SQL Review",
        description: "审查大表锁风险、无 WHERE 更新删除、隐式转换、索引缺失与回滚可行性",
        description_en: "Review proposed DDL/DML for locking hazards, missing WHERE, index gaps & rollback safety",
        category: SkillCategory::ChangeReview,
        target_kind: SkillTargetKind::Db,
        engines: &[],
        tags: &["ddl", "migration", "review", "bytebase", "lock", "评审", "上线", "变更"],
        risk_policy: SkillRisk::Readonly,
        save_report: false,
        prompt_template: r#"作为严格的数据变更评审 DBA，结合 {{target}} ({{engine}}) 引擎特性及已提供的表结构/索引上下文，审查拟上线 DDL/DML 脚本：
1. **锁与停机风险**：评估是否触发大表重建或排他锁，是否可用 Online DDL / INSTANT / `CREATE INDEX CONCURRENTLY` / 分批变更替代。
2. **数据安全红线**：拦截无 WHERE 的 UPDATE/DELETE、破坏性 DROP/TRUNCATE、非空列无默认值、字段缩容截断。
3. **性能与规范**：检查高频过滤/外键列索引缺失、隐式类型转换、字符集或排序规则不一致。
4. **回滚可行性**：标注不可逆变更，输出「通过 / 需修改 / 阻断」评级、安全改写 SQL 与回滚预案。"#,
    },
    BuiltinSpec {
        id: "builtin-redis-health",
        slug: "redis-health",
        name: "Redis 巡检与大 Key 排查",
        name_en: "Redis Health & Big-Key Inspection",
        description: "原生控制台命令（禁 KEYS */FLUSH*）：INFO 碎片/淘汰/命中率、SLOWLOG 与 SCAN 抽样",
        description_en: "Safe Redis inspection using INFO, SLOWLOG, LATENCY and SCAN (never KEYS * or FLUSH)",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["redis"],
        tags: &["redis", "cache", "bigkey", "slowlog", "memory", "缓存", "大key", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 Redis 实例 {{target}} 执行只读健康巡检（仅输出 Catio 控制台可执行的原生 Redis 命令，禁止 `redis-cli` 包装；**严禁 `KEYS *` / `FLUSHALL` / `FLUSHDB` / `CONFIG` / `MONITOR` / `DEBUG` / `CLUSTER` / `EVAL` / `SHUTDOWN` 等危险或被 Catio 禁用的命令**；若为 Cluster 模式，明确注明当前仅反映所连单节点视角）：
1. `INFO server`、`INFO memory`（关注 `used_memory_human`、`maxmemory`、`mem_fragmentation_ratio` >1.5 或 <1.0）、`INFO stats`（命中率、`evicted_keys`、`rejected_connections`）。
2. `INFO clients`、`INFO replication`（连接数、`blocked_clients`、主从同步偏移）、`INFO persistence`（RDB/AOF 状态与 fork 耗时）与 `INFO keyspace`。
3. `SLOWLOG GET 20` 与 `LATENCY LATEST` 排查慢命令与延迟毛刺（注：若服务端未开启 `latency-monitor-threshold`，`LATENCY LATEST` 返回空属正常，标注 `N/A`）。
4. 使用 `SCAN 0 COUNT 100` 抽样，对采样 Key 仅使用有界命令 `MEMORY USAGE <key> SAMPLES 5`（**严禁 `SAMPLES 0`** 防大集合阻塞主线程）与 `TTL <key>` 评估潜在大 Key 及未设过期时间风险。"#,
    },
    BuiltinSpec {
        id: "builtin-es-health",
        slug: "es-health",
        name: "Elasticsearch 集群巡检",
        name_en: "Elasticsearch Cluster Inspection",
        description: "原生 REST API 诊断集群红黄状态、未分配分片根因、磁盘水位只读锁、JVM 与线程池拒绝",
        description_en: "Inspect ES cluster health, unassigned shards, disk watermarks, JVM heap & thread pools",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["elasticsearch"],
        tags: &["es", "elasticsearch", "shard", "jvm", "watermark", "分片", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 Elasticsearch 集群 {{target}} 执行只读健康巡检（使用原生 REST 请求格式，禁止 `curl` 包装；若部分接口返回 403 RBAC 权限受限，明确标注 `N/A`）：
1. 先查 `GET /_cluster/health`（核查 green/yellow/red、`number_of_nodes`、`active_shards`、`unassigned_shards`、`active_shards_percent`）。
2. `GET /_cat/nodes?v&h=ip,name,heap.percent,ram.percent,cpu,load_1m,node.role,master`（JVM Heap >75% 警告，>85% 严重）。
3. `GET /_cat/allocation?v`（检查磁盘 85%/90%/95% 水位线及 `read_only_allow_delete` 锁风险）。
4. 仅当 `unassigned_shards > 0` 或分片总数可控时查未分配分片与根因：先查 `GET /_cluster/allocation/explain` 定位首个未分配分片根因，必要时执行 `GET /_cat/shards?v&h=index,shard,prirep,state,unassigned.reason&s=state`（切勿在数万分片集群无过滤全量拉取健康分片）。
5. `GET /_cat/thread_pool/write,search?v&h=node_name,name,active,queue,rejected` 与 `GET /_tasks?actions=*search*,*reindex*`（不加 `detailed=true`，避免暴露查询条件中的敏感业务参数及返回体膨胀）。"#,
    },
    BuiltinSpec {
        id: "builtin-clickhouse-health",
        slug: "clickhouse-health",
        name: "ClickHouse 集群巡检",
        name_en: "ClickHouse Cluster Inspection",
        description: "Active Parts 过多风险、Merges/Mutations 积压、只读副本延迟与 query_log 慢/OOM 排查",
        description_en: "Inspect ClickHouse active parts, merges/mutations, readonly replicas & query_log OOMs",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["clickhouse"],
        tags: &["clickhouse", "ck", "ch", "parts", "merge", "olap", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 ClickHouse 实例 {{target}} 执行只读健康巡检：
1. 分区 Parts 风险：`SELECT database, table, partition, count() AS parts, formatReadableSize(sum(bytes_on_disk)) AS size FROM system.parts WHERE active GROUP BY database, table, partition ORDER BY parts DESC LIMIT 20;`（单分区 >300 parts 预警，防 Too many parts）。
2. Merges 与 Mutations 积压：`SELECT database, table, elapsed, progress, num_parts, formatReadableSize(total_size_bytes_compressed) AS size FROM system.merges ORDER BY elapsed DESC LIMIT 30;` 与 `SELECT database, table, mutation_id, command, parts_to_do, latest_fail_reason FROM system.mutations WHERE is_done = 0 LIMIT 20;`。
3. 副本健康：`SELECT database, table, is_readonly, absolute_delay, queue_size, active_replicas, total_replicas FROM system.replicas WHERE is_readonly = 1 OR absolute_delay > 60 OR queue_size > 50 LIMIT 30;`。
4. 磁盘水位：`SELECT name, formatReadableSize(free_space) AS free, formatReadableSize(total_space) AS total FROM system.disks;`。
5. 当前查询与近 24h Top 慢/高内存/异常查询（**查询 `system.query_log` 必须带分区与时间裁剪、`substring` 截断与 `LIMIT 20`**，防全表扫描日志表导致 OOM）：
   - `SELECT query_id, user, elapsed, formatReadableSize(memory_usage) AS mem, substring(query, 1, 200) AS sql FROM system.processes ORDER BY elapsed DESC LIMIT 30;`
   - `SELECT type, query_duration_ms, formatReadableSize(memory_usage) AS mem, exception_code, substring(query, 1, 200) AS sql FROM system.query_log WHERE event_date >= today() - 1 AND event_time >= now() - INTERVAL 24 HOUR AND type IN ('QueryFinish','ExceptionWhileProcessing') ORDER BY query_duration_ms DESC LIMIT 20;`。"#,
    },
    BuiltinSpec {
        id: "builtin-mongo-health",
        slug: "mongo-health",
        name: "MongoDB 健康巡检",
        name_en: "MongoDB Health Inspection",
        description: "控制台表达式核查集合索引覆盖、全集合扫描(COLLSCAN)风险与 ESR 复合索引建议",
        description_en: "Audit MongoDB collection indexes, COLLSCAN risks, collection sizes & ESR index design",
        category: SkillCategory::Inspection,
        target_kind: SkillTargetKind::Db,
        engines: &["mongodb"],
        tags: &["mongo", "mongodb", "collscan", "index", "文档库", "巡检"],
        risk_policy: SkillRisk::Readonly,
        save_report: true,
        prompt_template: r#"对 MongoDB 实例 {{target}} 执行只读健康巡检（严格使用 Catio Mongo 控制台支持的集合级只读表达式，禁止 `mongosh` CLI 包装；**严禁对大集合执行全表扫描的 `countDocuments({})`**；注：Catio Mongo 控制台不支持 `serverStatus()`、`rs.status()`、`currentOp()`、`.explain()`、`estimatedDocumentCount()` 等实例管理命令，相关集群指标明确标注 `N/A` 并建议通过 SSH `mongosh` 补充采集）：
1. 集合体积与元数据概览（O(1) 轻量采集）：对核心业务集合执行 `db.<collection>.aggregate([{"$collStats": {"storageStats": {}}}])`，核查文档数 `count`、平均文档体积 `avgObjSize`（警惕接近 16MB 上限）、数据/存储体积与索引总占比 `totalIndexSize`。
2. 索引定义与真实命中统计：执行 `db.<collection>.getIndexes()` 与 `db.<collection>.aggregate([{"$indexStats": {}}])`，识别零命中/冗余索引及缺少关键查询索引的风险。
3. 结合业务高频查询/聚合条件，审查全集合扫描（COLLSCAN）与大内存排序隐患，按 ESR 原则（Equality → Sort → Range）给出复合索引与 Schema 优化建议。"#,
    },
];
