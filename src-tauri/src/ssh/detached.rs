//! M4：Detached 远端脱离作业的 POSIX 脚本构建、解析、SFTP/dd 块读与安全取消原语。
//!
//! 严格遵循 Final v2.2 §3.4.5 安全与跨平台护栏：
//! - 弃用 `$XDG_RUNTIME_DIR`（systemd 断连即销毁 `/run/user/$UID`），改用剥离尾部 `/` 后的
//!   `$TMPDIR` / `/tmp` + `mktemp -d "$BASE/catio-job.XXXXXX"` + 属主与非软链强校验；
//! - 弃用 `/dev/fd/3`，改由 `stdin` 在 `umask 077` 下写 `run.sh` 且首行硬编码绝对路径自删；
//! - launcher 2s 轮询落地后先 `trap - EXIT` 再退出，兜底 trap 放在 `RUNNER` 自身；
//! - 纯 POSIX Watchdog 首行 `trap '' TERM` 防自杀，并由 `USR1` 回收 `sleep` 不留孤儿；
//! - 严格顺序轮询 `alive → exit.code/timed_out → stdout/stderr`，判态查 `timed_out` 防 SIGKILL 吞超时；
//! - 无 SFTP 回退纯 POSIX O(1) `dd bs=4096 | base64` 块读 + 越界安全 `get(head_skip..)`；
//! - 取消前硬校验 `pgid >= 2` / `pid >= 2`，不带 `--` 执行 `kill -<SIG> -$PGID`。

use std::io::SeekFrom;
use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;

use crate::ssh::exec::{shell_quote_posix, utf8_safe_prefix_len};
use crate::ssh::jobs::{CancelSignal, JobStatus};
use crate::ssh::manager::SessionManager;
use crate::ssh::SshError;

pub const DETACHED_DIR_PREFIX: &str = "catio-job.";
const SFTP_READ_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct DetachedMeta {
    pub remote_dir: String,
    pub pid: i64,
    pub pgid: i64,
    pub process_group_isolated: bool,
    /// 实际运行 `$USER_SHELL "$DIR/run.sh"` 的子进程 PID（用于 `nohup` 非隔离模式精准发信号与判活）。
    pub child_pid: i64,
    /// Watchdog 子 shell PID（无超时时为 0；取消前先发 `USR1` 拆除防留孤儿误杀复用 PGID）。
    pub watchdog_pid: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachedCancelOutcome {
    Confirmed,
    StillAlive,
    DirMismatch,
}

/// 严格校验远端 Detached 目录路径：
/// 必须为绝对路径、无控制字符/换行/NUL、无 `..` 段、且末级严格匹配 `^catio-job\.[A-Za-z0-9]{6,24}$`。
pub fn is_valid_detached_dir(path: &str) -> bool {
    if !path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    if path.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return false;
    }
    for seg in path.split('/') {
        if seg == ".." || seg == "." {
            return false;
        }
    }
    let Some(base) = path.rsplit('/').next() else {
        return false;
    };
    let Some(suffix) = base.strip_prefix(DETACHED_DIR_PREFIX) else {
        return false;
    };
    (6..=24).contains(&suffix.len()) && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// 构造 Detached 启动脚本（通过 `stdin` 接收用户待执行的 shell 脚本体，零命令行/heredoc 凭据泄露）：
///
/// 关键不变量：
/// 1. 在加载任何用户 `env` 之前计算 `BASE`（剥离尾部 `/` 兼容 macOS `$TMPDIR`），顺带清理同 `$BASE` 下
///    >24h 且已含 `exit.code` 的同属主旧目录；
/// 2. `mktemp -d "$BASE/catio-job.XXXXXX"`（无 `mktemp` 回退 `mkdir -m 700` 循环），强校验非软链+属主；
/// 3. 将 `rm -f -- '<quoted_dir>/run.sh'` 硬编码写入 `run.sh` 首行，再 `cat >> "$DIR/run.sh"` 写入用户脚本体；
/// 4. 白名单解析 `$SHELL`，按 `setsid` → `python3`/`perl os.setsid()` → `nohup` 启动独立 `RUNNER`；
/// 5. `RUNNER` 设兜底 `trap 'rm -f -- "$DIR/run.sh"' EXIT`，原子写 `pgid`，可选启动防自杀 POSIX Watchdog；
/// 6. launcher 25ms 步长轮询最多 2s 等待 `pgid`/`exit.code` 落地，落地后先 `trap - EXIT` 再打印协议头退出 0；
///    超时未落地则杀子进程退出 1（由 launcher 的 `EXIT` trap 清理 `run.sh`）。
pub fn build_detached_launcher_script(timeout_secs: Option<u64>) -> String {
    let to_secs = timeout_secs.unwrap_or(0);
    format!(
        r#"umask 077
BASE="${{TMPDIR:-/tmp}}"
while [ "${{#BASE}}" -gt 1 ] && [ "${{BASE%/}}" != "$BASE" ]; do BASE="${{BASE%/}}"; done
case "$BASE" in
  /*) ;;
  *) BASE="/tmp" ;;
esac
case "$BASE" in
  */..|*/../*) BASE="/tmp" ;;
esac
if [ -z "$BASE" ] || [ -L "$BASE" ] || [ ! -d "$BASE" ] || [ ! -w "$BASE" ]; then
  BASE="/tmp"
fi

# 顺带清理同 BASE 下 >24h 且已完结（含 exit.code）的同属主旧作业目录（不跟软链）
for d in "$BASE"/catio-job.*; do
  [ -L "$d" ] && continue
  [ -d "$d" ] && [ -O "$d" ] && [ -f "$d/exit.code" ] || continue
  if [ -n "$(find "$d/exit.code" -mmin +1440 2>/dev/null)" ]; then
    rm -rf -- "$d" 2>/dev/null || true
  fi
done

DIR=""
if command -v mktemp >/dev/null 2>&1; then
  DIR=$(mktemp -d "$BASE/catio-job.XXXXXX" 2>/dev/null || true)
fi
if [ -z "$DIR" ]; then
  i=0
  while [ "$i" -lt 32 ]; do
    cand="$BASE/catio-job.$$$(printf '%05d' "$i")"
    if mkdir -m 700 -- "$cand" 2>/dev/null; then
      DIR="$cand"
      break
    fi
    i=$((i + 1))
  done
fi

if [ -z "$DIR" ] || [ -L "$DIR" ] || [ ! -d "$DIR" ] || [ ! -O "$DIR" ]; then
  echo "failed to create secure detached job directory" >&2
  exit 1
fi
chmod 700 "$DIR" || exit 1

trap 'rm -f -- "$DIR/run.sh"' EXIT

: > "$DIR/stdout.log" || exit 1
: > "$DIR/stderr.log" || exit 1

ESC_RUN=$(printf '%s' "$DIR/run.sh" | sed "s/'/'\\\\''/g")
printf "rm -f -- '%s'\n" "$ESC_RUN" > "$DIR/run.sh" || exit 1
cat >> "$DIR/run.sh" || exit 1
chmod 600 "$DIR/run.sh" 2>/dev/null || true

USER_SHELL="/bin/sh"
if [ -n "${{SHELL:-}}" ] && [ -f "$SHELL" ] && [ -x "$SHELL" ]; then
  SH_BASE=$(basename -- "$SHELL" 2>/dev/null || true)
  case "$SH_BASE" in
    bash|zsh|ksh|ash|dash|sh) USER_SHELL="$SHELL" ;;
  esac
fi

RUNNER_CODE='
DIR="$1"
USER_SHELL="$2"
TIMEOUT_SECS="$3"
ISOLATED="$4"
trap '\''rm -f -- "$DIR/run.sh"'\'' EXIT
# 非空 trap handler 使 RUNNER 不会在 SIGTERM/SIGHUP 时早于用户子进程死亡而误报 killedConfirmed，
# 同时 execve 按 POSIX 自动将用户子进程的 SIGTERM/SIGHUP 恢复为 SIG_DFL。
trap '\'':'\'' TERM HUP
PID=$$
PGID="$PID"
if [ "$ISOLATED" = "0" ]; then
  RAW_PG=$(ps -o pgid= -p "$PID" 2>/dev/null | tr -d " \t\r\n" || true)
  case "$RAW_PG" in
    ""|*[!0-9]*) PGID="$PID" ;;
    *) PGID="$RAW_PG" ;;
  esac
fi

"$USER_SHELL" "$DIR/run.sh" </dev/null >>"$DIR/stdout.log" 2>>"$DIR/stderr.log" &
CHILD_PID=$!

WD_PID=0
if [ "$TIMEOUT_SECS" -gt 0 ] 2>/dev/null; then
  (
    # 严禁使用 `trap "" TERM`（SIG_IGN 会经 execve 继承给 sleep，导致 kill "$sp" 失效泄漏孤儿 sleep）！
    # 使用非空 handler `trap ':' TERM HUP`：Watchdog 自身不自杀，而 sleep 经 execve 恢复 SIG_DFL。
    trap '\'':'\'' TERM HUP
    WD_CANCELLED=0
    sp=""
    trap '\''WD_CANCELLED=1; [ -n "$sp" ] && kill -KILL "$sp" 2>/dev/null; exit 0'\'' USR1
    sleep "$TIMEOUT_SECS" &
    sp=$!
    if [ "$WD_CANCELLED" = "1" ]; then
      kill -KILL "$sp" 2>/dev/null || true
      exit 0
    fi
    WEC=0
    while :; do
      wait "$sp"
      WEC=$?
      if [ "$WD_CANCELLED" = "1" ]; then
        kill -KILL "$sp" 2>/dev/null || true
        exit 0
      fi
      if ! kill -0 "$sp" 2>/dev/null; then
        break
      fi
    done
    # 仅在 sleep 自然满时退出（exit 0）时才判超时；若 sleep 被信号杀死（取消）直接退出绝不误写 timed_out！
    if [ "$WEC" -ne 0 ]; then
      exit 0
    fi
    printf "1\n" > "$DIR/timed_out.tmp" && mv -f -- "$DIR/timed_out.tmp" "$DIR/timed_out"
    if [ "$ISOLATED" = "1" ] && [ "$PGID" -ge 2 ] 2>/dev/null; then
      kill -TERM "-$PGID" 2>/dev/null || true
      sleep 2
      kill -KILL "-$PGID" 2>/dev/null || true
    elif [ "$CHILD_PID" -ge 2 ] 2>/dev/null; then
      kill -TERM "$CHILD_PID" 2>/dev/null || true
      sleep 2
      kill -KILL "$CHILD_PID" 2>/dev/null || true
    fi
  ) </dev/null >/dev/null 2>&1 &
  WD_PID=$!
fi

printf "%s %s %s %s %s\n" "$PID" "$PGID" "$ISOLATED" "$CHILD_PID" "$WD_PID" > "$DIR/pgid.tmp" && mv -f -- "$DIR/pgid.tmp" "$DIR/pgid"

EC=0
while :; do
  wait "$CHILD_PID"
  EC=$?
  if ! kill -0 "$CHILD_PID" 2>/dev/null; then
    break
  fi
done
if [ "$WD_PID" -ge 2 ] 2>/dev/null; then
  kill -USR1 "$WD_PID" 2>/dev/null || true
fi
printf "%s\n" "$EC" > "$DIR/exit.code.tmp" && mv -f -- "$DIR/exit.code.tmp" "$DIR/exit.code"
exit "$EC"
'

SPAWN_PID=""
if command -v setsid >/dev/null 2>&1; then
  setsid /bin/sh -c "$RUNNER_CODE" catio-runner "$DIR" "$USER_SHELL" "{to_secs}" "1" </dev/null >/dev/null 2>&1 &
  SPAWN_PID=$!
elif command -v python3 >/dev/null 2>&1 && python3 -c 'import os' >/dev/null 2>&1; then
  python3 -c 'import os,sys; os.setsid(); os.execv("/bin/sh", ["/bin/sh", "-c", sys.argv[1], "catio-runner", sys.argv[2], sys.argv[3], sys.argv[4], "1"])' "$RUNNER_CODE" "$DIR" "$USER_SHELL" "{to_secs}" </dev/null >/dev/null 2>&1 &
  SPAWN_PID=$!
elif command -v perl >/dev/null 2>&1 && perl -MPOSIX -e 'exit 0' >/dev/null 2>&1; then
  perl -MPOSIX -e 'POSIX::setsid(); exec("/bin/sh", "-c", $ARGV[0], "catio-runner", $ARGV[1], $ARGV[2], $ARGV[3], "1")' "$RUNNER_CODE" "$DIR" "$USER_SHELL" "{to_secs}" </dev/null >/dev/null 2>&1 &
  SPAWN_PID=$!
else
  nohup /bin/sh -c "$RUNNER_CODE" catio-runner "$DIR" "$USER_SHELL" "{to_secs}" "0" </dev/null >/dev/null 2>&1 &
  SPAWN_PID=$!
fi

# 同步等待最多 2s 直到 pgid 或 exit.code 落地（先查文件再睡，省去快命令 25ms 盲等）。
READY=0
if [ -f "$DIR/pgid" ] || [ -f "$DIR/exit.code" ]; then
  READY=1
else
  USE_FRAC=1
  sleep 0.025 2>/dev/null || USE_FRAC=0
  WAIT_I=0
  MAX_I=80
  if [ "$USE_FRAC" = "0" ]; then MAX_I=3; fi
  while [ "$WAIT_I" -lt "$MAX_I" ]; do
    if [ -f "$DIR/pgid" ] || [ -f "$DIR/exit.code" ]; then
      READY=1
      break
    fi
    if [ "$USE_FRAC" = "1" ]; then sleep 0.025; else sleep 1; fi
    WAIT_I=$((WAIT_I + 1))
  done
fi

if [ "$READY" != "1" ]; then
  if [ -n "$SPAWN_PID" ]; then kill "$SPAWN_PID" 2>/dev/null || true; fi
  echo "detached runner failed to initialize within 2s" >&2
  exit 1
fi

trap - EXIT
printf "CATIO_DIR=%s\n" "$DIR"
META_LINE=$(cat "$DIR/pgid" 2>/dev/null || printf "%s %s 0 %s 0" "${{SPAWN_PID:-0}}" "${{SPAWN_PID:-0}}" "${{SPAWN_PID:-0}}")
printf "CATIO_META=%s\n" "$META_LINE"
exit 0
"#
    )
}

/// 解析 launcher 输出的 `CATIO_DIR=` 与 `CATIO_META=<pid> <pgid> <isolated> [child_pid] [wd_pid]`。
pub fn parse_detached_launch_output(stdout: &str) -> Result<DetachedMeta, String> {
    let mut remote_dir: Option<String> = None;
    let mut meta_line: Option<String> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(d) = trimmed.strip_prefix("CATIO_DIR=") {
            remote_dir = Some(d.trim().to_string());
        } else if let Some(m) = trimmed.strip_prefix("CATIO_META=") {
            meta_line = Some(m.trim().to_string());
        }
    }
    let dir = remote_dir.ok_or_else(|| "detached launcher did not return CATIO_DIR".to_string())?;
    if !is_valid_detached_dir(&dir) {
        return Err(format!(
            "detached launcher returned invalid remote directory: '{dir}'"
        ));
    }

    let mut pid = 0i64;
    let mut pgid = 0i64;
    let mut isolated = false;
    let mut child_pid = 0i64;
    let mut watchdog_pid = 0i64;
    if let Some(m) = meta_line {
        let parts: Vec<&str> = m.split_whitespace().collect();
        if let Some(p) = parts.first().and_then(|s| s.parse::<i64>().ok()) {
            pid = p;
        }
        if let Some(g) = parts.get(1).and_then(|s| s.parse::<i64>().ok()) {
            pgid = g;
        }
        if let Some(iso) = parts.get(2) {
            isolated = *iso == "1";
        }
        if let Some(cp) = parts.get(3).and_then(|s| s.parse::<i64>().ok()) {
            child_pid = cp;
        }
        if let Some(wp) = parts.get(4).and_then(|s| s.parse::<i64>().ok()) {
            watchdog_pid = wp;
        }
    }
    if child_pid < 2 {
        child_pid = pid;
    }
    Ok(DetachedMeta {
        remote_dir: dir,
        pid,
        pgid,
        process_group_isolated: isolated,
        child_pid,
        watchdog_pid,
    })
}

/// 构造单次严格顺序探测脚本：
/// ① 验证 `$DIR` 与 `$DIR/pgid` 身份匹配（防跨主机重连错目录）→ ② 采样 `alive`（隔离模式检全组 `-$PGID`，
/// `nohup` 模式检用户子进程 `$CHILD_PID`）→ ③ 读 `exit.code` 与 `timed_out`（缺 exit.code 且 alive==0 立刻复查）
/// → ④ 读两日志文件大小与可选的 `dd bs=4096 | base64` 增量内容，结尾必带 `---CATIO_END---` 哨兵。
pub fn build_detached_probe_script(
    meta: &DetachedMeta,
    dd_ranges: Option<(u64, usize, u64, usize)>,
) -> String {
    let qdir = shell_quote_posix(&meta.remote_dir);
    let iso_str = if meta.process_group_isolated { "1" } else { "0" };
    let alive_check = if meta.process_group_isolated && meta.pgid >= 2 {
        format!("if kill -0 -{} 2>/dev/null; then ALIVE=1; else ALIVE=0; fi", meta.pgid)
    } else {
        let target_pid = if meta.child_pid >= 2 { meta.child_pid } else { meta.pid };
        if target_pid >= 2 {
            format!("if kill -0 {target_pid} 2>/dev/null; then ALIVE=1; else ALIVE=0; fi")
        } else {
            "ALIVE=0".to_string()
        }
    };

    let dd_section = if let Some((out_off, out_lim, err_off, err_lim)) = dd_ranges {
        let mut s = String::new();
        s.push_str("echo '---CATIO_OUT---'\n");
        if out_lim > 0 {
            let skip = out_off / 4096;
            let head_skip = out_off % 4096;
            let count = (head_skip + out_lim as u64 + 4095) / 4096;
            s.push_str(&format!(
                "dd if=\"$DIR/stdout.log\" bs=4096 skip={skip} count={count} 2>/dev/null | base64 2>/dev/null || true\n"
            ));
        }
        s.push_str("echo '---CATIO_ERR---'\n");
        if err_lim > 0 {
            let skip = err_off / 4096;
            let head_skip = err_off % 4096;
            let count = (head_skip + err_lim as u64 + 4095) / 4096;
            s.push_str(&format!(
                "dd if=\"$DIR/stderr.log\" bs=4096 skip={skip} count={count} 2>/dev/null | base64 2>/dev/null || true\n"
            ));
        }
        s.push_str("echo '---CATIO_END---'\n");
        s
    } else {
        "echo '---CATIO_END---'\n".to_string()
    };

    format!(
        r#"DIR={qdir}
if [ ! -d "$DIR" ]; then
  echo "MISSING=1"
  echo "---CATIO_END---"
  exit 0
fi
if [ -f "$DIR/pgid" ]; then
  read -r F_PID F_PGID F_ISO _ < "$DIR/pgid" 2>/dev/null || true
  if [ "$F_PID" != "{pid}" ] || [ "$F_PGID" != "{pgid}" ] || [ "$F_ISO" != "{iso_str}" ]; then
    echo "MISSING=1"
    echo "---CATIO_END---"
    exit 0
  fi
fi
{alive_check}
HAS_EXIT=0
EXIT_VAL=""
TIMED_OUT=0
if [ -f "$DIR/exit.code" ]; then
  HAS_EXIT=1
  EXIT_VAL=$(cat "$DIR/exit.code" 2>/dev/null | tr -d '\r\n ')
fi
if [ -f "$DIR/timed_out" ]; then TIMED_OUT=1; fi
if [ "$HAS_EXIT" = "0" ] && [ "$ALIVE" = "0" ]; then
  if [ -f "$DIR/exit.code" ]; then
    HAS_EXIT=1
    EXIT_VAL=$(cat "$DIR/exit.code" 2>/dev/null | tr -d '\r\n ')
  fi
  if [ -f "$DIR/timed_out" ]; then TIMED_OUT=1; fi
fi
OUT_SZ=$(wc -c < "$DIR/stdout.log" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
ERR_SZ=$(wc -c < "$DIR/stderr.log" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
printf "ALIVE=%s\nHAS_EXIT=%s\nEXIT_VAL=%s\nTIMED_OUT=%s\nOUT_SZ=%s\nERR_SZ=%s\n" \
  "$ALIVE" "$HAS_EXIT" "$EXIT_VAL" "$TIMED_OUT" "${{OUT_SZ:-0}}" "${{ERR_SZ:-0}}"
{dd_section}"#,
        pid = meta.pid,
        pgid = meta.pgid,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedProbeResult {
    pub status: JobStatus,
    pub exit_code: Option<u32>,
    pub exit_signal: Option<String>,
    pub error: Option<String>,
    pub stdout_size: u64,
    pub stderr_size: u64,
    pub stdout_bytes: Option<Vec<u8>>,
    pub stderr_bytes: Option<Vec<u8>>,
}

fn decode_dd_base64_slice(b64_lines: &str, head_skip: usize, limit: usize) -> Result<Vec<u8>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let cleaned: Vec<u8> = b64_lines
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .map_err(|e| format!("detached dd base64 payload corrupted: {e}"))?;
    let sliced = decoded.get(head_skip..).unwrap_or(&[]);
    let take = sliced.len().min(limit);
    Ok(sliced[..take].to_vec())
}

/// 解析探测输出并应用 Final v2.2 §3.4.5 严格判态规则（强校验哨兵与字段完整性，防止截断输出误判 `KILLED_OR_LOST`）。
pub fn parse_detached_probe_output(
    raw: &str,
    dd_slice_params: Option<(usize, usize, usize, usize)>,
) -> Result<DetachedProbeResult, String> {
    let mut missing = false;
    let mut saw_alive = false;
    let mut saw_end = false;
    let mut alive = false;
    let mut has_exit = false;
    let mut exit_val = String::new();
    let mut timed_out = false;
    let mut out_sz = 0u64;
    let mut err_sz = 0u64;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Header,
        Out,
        Err,
    }
    let mut sec = Section::Header;
    let mut out_b64 = String::new();
    let mut err_b64 = String::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "---CATIO_OUT---" {
            sec = Section::Out;
            continue;
        }
        if trimmed == "---CATIO_ERR---" {
            sec = Section::Err;
            continue;
        }
        if trimmed == "---CATIO_END---" {
            saw_end = true;
            break;
        }
        match sec {
            Section::Header => {
                if let Some(v) = trimmed.strip_prefix("MISSING=") {
                    missing = v == "1";
                } else if let Some(v) = trimmed.strip_prefix("ALIVE=") {
                    saw_alive = true;
                    alive = v == "1";
                } else if let Some(v) = trimmed.strip_prefix("HAS_EXIT=") {
                    has_exit = v == "1";
                } else if let Some(v) = trimmed.strip_prefix("EXIT_VAL=") {
                    exit_val = v.to_string();
                } else if let Some(v) = trimmed.strip_prefix("TIMED_OUT=") {
                    timed_out = v == "1";
                } else if let Some(v) = trimmed.strip_prefix("OUT_SZ=") {
                    out_sz = v.parse::<u64>().unwrap_or(0);
                } else if let Some(v) = trimmed.strip_prefix("ERR_SZ=") {
                    err_sz = v.parse::<u64>().unwrap_or(0);
                }
            }
            Section::Out => out_b64.push_str(trimmed),
            Section::Err => err_b64.push_str(trimmed),
        }
    }

    if !saw_end && !missing {
        return Err("detached probe output incomplete or missing end sentinel".into());
    }

    if missing {
        return Ok(DetachedProbeResult {
            status: JobStatus::Completed,
            exit_code: None,
            exit_signal: Some("DIR_MISSING".into()),
            error: Some("remote detached job directory disappeared or did not match job identity (host rebooted, /tmp cleaned, or wrong host)".into()),
            stdout_size: 0,
            stderr_size: 0,
            stdout_bytes: None,
            stderr_bytes: None,
        });
    }

    if !saw_alive {
        return Err("detached probe output missing ALIVE status".into());
    }

    let (status, exit_code, exit_signal, error) = if has_exit {
        if timed_out {
            (JobStatus::TimedOut, exit_val.parse::<u32>().ok(), None, None)
        } else if let Ok(code) = exit_val.parse::<u32>() {
            (JobStatus::Completed, Some(code), None, None)
        } else {
            // 空或损坏的 exit.code 按异常终态处理，绝不卡在 running。
            (
                JobStatus::Completed,
                None,
                None,
                Some(format!("malformed exit.code content: '{exit_val}'")),
            )
        }
    } else if !alive {
        // 关键防丢超时：watchdog 发 SIGKILL 同步杀死 RUNNER 时来不及写 exit.code，必须先查 timed_out！
        if timed_out {
            (JobStatus::TimedOut, None, Some("KILL".into()), None)
        } else {
            (
                JobStatus::Completed,
                None,
                Some("KILLED_OR_LOST".into()),
                Some("remote detached runner exited without writing exit.code".into()),
            )
        }
    } else {
        (JobStatus::Running, None, None, None)
    };

    let (stdout_bytes, stderr_bytes) = if let Some((out_head_skip, out_lim, err_head_skip, err_lim)) =
        dd_slice_params
    {
        (
            Some(decode_dd_base64_slice(&out_b64, out_head_skip, out_lim)?),
            Some(decode_dd_base64_slice(&err_b64, err_head_skip, err_lim)?),
        )
    } else {
        (None, None)
    };

    Ok(DetachedProbeResult {
        status,
        exit_code,
        exit_signal,
        error,
        stdout_size: out_sz,
        stderr_size: err_sz,
        stdout_bytes,
        stderr_bytes,
    })
}

/// 将读取的原始字节按 UTF-8 边界对齐：
/// - 终态且已到文件尾：按 lossy 全量交付；
/// - 未终态且当前只有 `< 4` 字节的尾部不完整多字节序列（`safe == 0 && reached_end && raw.len() < 4`）：
///   暂不吐 `\u{FFFD}`、不推进 `next_offset`，等后续字节到达后再解码；
/// - 其余情况若 `safe == 0`（如起始就是非法字节且已 `>= 4` 字节）正常推进避免活锁。
pub fn align_detached_bytes(raw: &[u8], offset: u64, total_size: u64, is_terminal: bool) -> (String, u64, bool) {
    if raw.is_empty() {
        return (String::new(), offset, offset < total_size);
    }
    let reached_end = offset.saturating_add(raw.len() as u64) >= total_size;
    let aligned = if is_terminal && reached_end {
        raw.len()
    } else {
        let safe = utf8_safe_prefix_len(raw);
        if safe == 0 {
            if reached_end && raw.len() < 4 {
                // 等待多字节 UTF-8 字符的剩余字节到达，绝不提前吐 U+FFFD。
                return (String::new(), offset, false);
            }
            raw.len()
        } else {
            safe
        }
    };
    let next = offset.saturating_add(aligned as u64);
    (
        String::from_utf8_lossy(&raw[..aligned]).into_owned(),
        next,
        next < total_size,
    )
}

/// SFTP 优先增量读：`seek(offset) + read(limit)`（透传 `CancellationToken`，带 15s 单次读超时）。
pub async fn sftp_read_range_bounded(
    mgr: &SessionManager,
    session_id: &str,
    remote_path: &str,
    offset: u64,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, SshError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let sftp = crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, cancel).await?;
    let mut f = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SshError::Cancelled),
        res = tokio::time::timeout(
            SFTP_READ_TIMEOUT,
            sftp.open_with_flags(remote_path, russh_sftp::protocol::OpenFlags::READ),
        ) => {
            res.map_err(|_| SshError::Io("sftp open timed out".into()))?
               .map_err(|e| SshError::Sftp(e.to_string()))?
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SshError::Cancelled),
        res = tokio::time::timeout(SFTP_READ_TIMEOUT, f.seek(SeekFrom::Start(offset))) => {
            res.map_err(|_| SshError::Io("sftp seek timed out".into()))?
               .map_err(|e| SshError::Sftp(e.to_string()))?;
        }
    };
    let mut out = Vec::with_capacity(limit.min(64 * 1024));
    let mut buf = vec![0u8; 32 * 1024];
    while out.len() < limit {
        let need = (limit - out.len()).min(buf.len());
        let n = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(SshError::Cancelled),
            res = tokio::time::timeout(SFTP_READ_TIMEOUT, f.read(&mut buf[..need])) => {
                res.map_err(|_| SshError::Io("sftp range read timed out".into()))?
                   .map_err(|e| SshError::Sftp(e.to_string()))?
            }
        };
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// 构造 Detached 安全取消脚本：
/// - 严格在 Rust 侧校验 `pid >= 2` / `pgid >= 2` / `child_pid >= 2`，杜绝 `kill -TERM -1`；
/// - 远端先硬核验 `[ -d "$DIR" ] && [ -f "$DIR/pgid" ]` 且前三字段精确匹配，防主机重启/PID 复用/错主机盲杀！
/// - 先用 `kill -USR1 $WD_PID` 拆除 Watchdog（防留孤儿在超时后误杀复用 PGID）；
/// - 隔离模式对全进程组 `-$PGID` 发信号并以 `kill -0 -$PGID` 判全组存活（绝不因外层 RUNNER 先死假阳性）；
/// - `nohup` 非隔离模式精准对 `CHILD_PID` 发信号与判活（绝不漏杀用户子进程）；
/// - 按小数 `sleep` 能力动态缩放轮询次数，确保无论 Linux/macOS/BusyBox 2s 后必升级 `SIGKILL`。
pub fn build_detached_cancel_script(
    meta: &DetachedMeta,
    signal: CancelSignal,
    force: bool,
) -> Result<String, String> {
    if !is_valid_detached_dir(&meta.remote_dir) {
        return Err(format!("invalid detached directory: '{}'", meta.remote_dir));
    }
    let (target, check_target) = if meta.process_group_isolated {
        if meta.pgid < 2 {
            return Err(format!(
                "refusing to signal unsafe pgid {} (must be >= 2)",
                meta.pgid
            ));
        }
        let g = format!("-{}", meta.pgid);
        (g.clone(), g)
    } else {
        let target_pid = if meta.child_pid >= 2 { meta.child_pid } else { meta.pid };
        if target_pid < 2 {
            return Err(format!(
                "refusing to signal unsafe pid {} (must be >= 2)",
                target_pid
            ));
        }
        let p = format!("{target_pid}");
        (p.clone(), p)
    };
    let sig_name = match signal {
        CancelSignal::Int => "INT",
        CancelSignal::Term => "TERM",
        CancelSignal::Kill => "KILL",
        CancelSignal::Hup => "HUP",
    };
    let qdir = shell_quote_posix(&meta.remote_dir);
    let do_force = if force && signal != CancelSignal::Kill { 1 } else { 0 };
    let iso_str = if meta.process_group_isolated { "1" } else { "0" };
    let wd_disarm = if meta.watchdog_pid >= 2 {
        format!("kill -USR1 {} 2>/dev/null || true", meta.watchdog_pid)
    } else {
        ":".to_string()
    };
    let wd_kill = if meta.watchdog_pid >= 2 {
        format!("kill -KILL {} 2>/dev/null || true", meta.watchdog_pid)
    } else {
        ":".to_string()
    };

    Ok(format!(
        r#"DIR={qdir}
if [ ! -d "$DIR" ] || [ ! -f "$DIR/pgid" ]; then
  echo "DIR_MISMATCH=1"
  exit 0
fi
read -r F_PID F_PGID F_ISO _ < "$DIR/pgid" 2>/dev/null || true
if [ "$F_PID" != "{pid}" ] || [ "$F_PGID" != "{pgid}" ] || [ "$F_ISO" != "{iso_str}" ]; then
  echo "DIR_MISMATCH=1"
  exit 0
fi
{wd_disarm}
if ! kill -0 {check_target} 2>/dev/null; then
  echo "KILLED_CONFIRMED=1"
  exit 0
fi
kill -{sig_name} {target} 2>/dev/null || true
USE_FRAC=""
i=0
MAX_I=20
while [ "$i" -lt "$MAX_I" ]; do
  if ! kill -0 {check_target} 2>/dev/null; then
    echo "KILLED_CONFIRMED=1"
    exit 0
  fi
  if [ -z "$USE_FRAC" ]; then
    if sleep 0.1 2>/dev/null; then
      USE_FRAC=1
      MAX_I=20
    else
      USE_FRAC=0
      MAX_I=2
      sleep 1
    fi
  elif [ "$USE_FRAC" = "1" ]; then
    sleep 0.1
  else
    sleep 1
  fi
  i=$((i + 1))
done
if [ "{do_force}" = "1" ]; then
  {wd_kill}
  kill -KILL {target} 2>/dev/null || true
  i=0
  while [ "$i" -lt "$MAX_I" ]; do
    if ! kill -0 {check_target} 2>/dev/null; then
      echo "KILLED_CONFIRMED=1"
      exit 0
    fi
    if [ "$USE_FRAC" = "1" ]; then sleep 0.1; else sleep 1; fi
    i=$((i + 1))
  done
fi
if ! kill -0 {check_target} 2>/dev/null; then
  echo "KILLED_CONFIRMED=1"
else
  echo "KILLED_CONFIRMED=0"
fi
"#,
        pid = meta.pid,
        pgid = meta.pgid,
    ))
}

pub fn parse_detached_cancel_outcome(stdout: &str) -> DetachedCancelOutcome {
    for line in stdout.lines() {
        let t = line.trim();
        if t == "DIR_MISMATCH=1" {
            return DetachedCancelOutcome::DirMismatch;
        }
        if t == "KILLED_CONFIRMED=1" {
            return DetachedCancelOutcome::Confirmed;
        }
    }
    DetachedCancelOutcome::StillAlive
}

pub fn parse_killed_confirmed(stdout: &str) -> bool {
    parse_detached_cancel_outcome(stdout) == DetachedCancelOutcome::Confirmed
}

/// 构造过期 Detached 作业目录的受控清理命令（经 `is_valid_detached_dir` 双重护栏）。
pub fn build_detached_cleanup_cmd(remote_dir: &str) -> Option<String> {
    if !is_valid_detached_dir(remote_dir) {
        return None;
    }
    Some(format!("rm -rf -- {}", shell_quote_posix(remote_dir)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_detached_dir_strictly_matches_prefix_and_rejects_traversal() {
        assert!(is_valid_detached_dir("/tmp/catio-job.Ab12Cd"));
        assert!(is_valid_detached_dir("/var/folders/xx/T/catio-job.a1b2c3d4e5"));
        assert!(!is_valid_detached_dir("/tmp"));
        assert!(!is_valid_detached_dir("/tmp/catio-job.abc")); // < 6 chars
        assert!(!is_valid_detached_dir("/tmp/catio-job.ab12cd/"));
        assert!(!is_valid_detached_dir("/tmp/../catio-job.ab12cd"));
        assert!(!is_valid_detached_dir("relative/catio-job.ab12cd"));
        assert!(!is_valid_detached_dir("/tmp/catio-job.ab;rm"));
        assert!(!is_valid_detached_dir("/tmp/catio-job.ab12cd\n"));
    }

    #[test]
    fn cancel_script_refuses_unsafe_pgid_or_pid_below_two() {
        let bad_pgid = DetachedMeta {
            remote_dir: "/tmp/catio-job.Ab12Cd".into(),
            pid: 100,
            pgid: 1,
            process_group_isolated: true,
            child_pid: 101,
            watchdog_pid: 0,
        };
        assert!(build_detached_cancel_script(&bad_pgid, CancelSignal::Term, true).is_err());

        let bad_pid = DetachedMeta {
            remote_dir: "/tmp/catio-job.Ab12Cd".into(),
            pid: 0,
            pgid: 0,
            process_group_isolated: false,
            child_pid: 0,
            watchdog_pid: 0,
        };
        assert!(build_detached_cancel_script(&bad_pid, CancelSignal::Term, true).is_err());

        let good = DetachedMeta {
            remote_dir: "/tmp/catio-job.Ab12Cd".into(),
            pid: 4321,
            pgid: 4321,
            process_group_isolated: true,
            child_pid: 4322,
            watchdog_pid: 4323,
        };
        let script = build_detached_cancel_script(&good, CancelSignal::Term, true).unwrap();
        assert!(script.contains("kill -TERM -4321"));
        assert!(script.contains("kill -KILL -4321"));
        assert!(script.contains("kill -0 -4321"));
        assert!(script.contains("kill -USR1 4323"));
        assert!(script.contains("DIR_MISMATCH=1"));
        assert!(!script.contains("kill -TERM --"));
    }

    #[test]
    fn parse_probe_output_handles_watchdog_sigkill_sentinel_check_and_utf8_hold() {
        // 1) Watchdog SIGKILL 同步杀死了 RUNNER 来不及写 exit.code，但 timed_out=1 已落地 → 必须判 timed_out！
        let raw_to = "ALIVE=0\nHAS_EXIT=0\nEXIT_VAL=\nTIMED_OUT=1\nOUT_SZ=0\nERR_SZ=0\n---CATIO_END---\n";
        let r = parse_detached_probe_output(raw_to, None).unwrap();
        assert_eq!(r.status, JobStatus::TimedOut);

        // 2) 非超时被外力杀掉无 exit.code → 终态 KILLED_OR_LOST（绝不卡 running）
        let raw_lost = "ALIVE=0\nHAS_EXIT=0\nEXIT_VAL=\nTIMED_OUT=0\nOUT_SZ=0\nERR_SZ=0\n---CATIO_END---\n";
        let r2 = parse_detached_probe_output(raw_lost, None).unwrap();
        assert_eq!(r2.status, JobStatus::Completed);
        assert_eq!(r2.exit_signal.as_deref(), Some("KILLED_OR_LOST"));

        // 3) 截断/空输出缺哨兵必须报错，绝不误判 KILLED_OR_LOST！
        assert!(parse_detached_probe_output("", None).is_err());
        assert!(parse_detached_probe_output("ALIVE=0\nHAS_EXIT=0\n", None).is_err());

        // 4) dd 解码长度短于 head_skip 时不得 panic（返回空 Vec）；损坏 base64 必须报错而非静默活锁
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"hi");
        let raw_short = format!(
            "ALIVE=1\nHAS_EXIT=0\nEXIT_VAL=\nTIMED_OUT=0\nOUT_SZ=2\nERR_SZ=0\n---CATIO_OUT---\n{b64}\n---CATIO_ERR---\n---CATIO_END---\n"
        );
        let r3 = parse_detached_probe_output(&raw_short, Some((100, 50, 0, 0))).unwrap();
        assert_eq!(r3.stdout_bytes.unwrap(), Vec::<u8>::new());

        let raw_corrupt = "ALIVE=1\nHAS_EXIT=0\nEXIT_VAL=\nTIMED_OUT=0\nOUT_SZ=10\nERR_SZ=0\n---CATIO_OUT---\n!!!not-base64!!!\n---CATIO_ERR---\n---CATIO_END---\n";
        assert!(parse_detached_probe_output(raw_corrupt, Some((0, 10, 0, 0))).is_err());

        // 5) 未终态跨包不足 4 字节不完整 UTF-8 不吐 U+FFFD、不推进 offset
        let partial_han = &"中".as_bytes()[..2];
        let (text, next, more) = align_detached_bytes(partial_han, 10, 12, false);
        assert_eq!(text, "");
        assert_eq!(next, 10);
        assert!(!more);
    }

    /// 真实 POSIX `/bin/sh` 端到端测试（在 macOS/Linux 上直接执行生成的 launcher、watchdog、
    /// dd 块读 probe 与 cancel 脚本，实测每行 shell 语法与行为）！
    #[cfg(unix)]
    #[test]
    fn real_posix_sh_executes_detached_launcher_self_delete_probe_watchdog_and_cancel() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let tmp_base = tempfile::tempdir().unwrap();
        // 故意在 TMPDIR 末尾加双斜杠测试 macOS 风格尾斜杠剥离！
        let messy_tmpdir = format!("{}//", tmp_base.path().display());

        // ── 场景 1：正常快速命令 → run.sh 首行自删、stdout/stderr + exitCode 精确采集 ──
        let launcher = build_detached_launcher_script(None);
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&launcher)
            .env("TMPDIR", &messy_tmpdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"echo hello-detached\necho warn-detached >&2\nexit 7\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "launcher failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let meta = parse_detached_launch_output(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert!(meta.remote_dir.starts_with(tmp_base.path().to_str().unwrap()));
        assert!(!meta.remote_dir.contains("//"));

        // 轮询直到退出
        let mut probe_res = None;
        for _ in 0..40 {
            let probe_script =
                build_detached_probe_script(&meta, Some((0, 4096, 0, 4096)));
            let po = Command::new("/bin/sh")
                .arg("-c")
                .arg(&probe_script)
                .output()
                .unwrap();
            let parsed = parse_detached_probe_output(
                &String::from_utf8_lossy(&po.stdout),
                Some((0, 4096, 0, 4096)),
            )
            .unwrap();
            if parsed.status.is_terminal() {
                probe_res = Some(parsed);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let pr = probe_res.expect("detached command must finish promptly");
        assert_eq!(pr.status, JobStatus::Completed);
        assert_eq!(pr.exit_code, Some(7));
        assert_eq!(
            String::from_utf8_lossy(&pr.stdout_bytes.unwrap()),
            "hello-detached\n"
        );
        assert_eq!(
            String::from_utf8_lossy(&pr.stderr_bytes.unwrap()),
            "warn-detached\n"
        );
        // 断言 run.sh 已被首行自删，零凭据残留！
        assert!(
            !std::path::Path::new(&meta.remote_dir).join("run.sh").exists(),
            "run.sh must be self-deleted immediately on start"
        );

        // ── 场景 2：长运行命令 + cancel 脚本 → 安全发信号确认杀死 ──
        let mut child2 = Command::new("/bin/sh")
            .arg("-c")
            .arg(&launcher)
            .env("TMPDIR", tmp_base.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child2
            .stdin
            .take()
            .unwrap()
            .write_all(b"echo started\nsleep 30\n")
            .unwrap();
        let out2 = child2.wait_with_output().unwrap();
        assert!(out2.status.success());
        let meta2 = parse_detached_launch_output(&String::from_utf8_lossy(&out2.stdout)).unwrap();
        assert!(meta2.pid >= 2);
        assert!(meta2.pgid >= 2);

        let cancel_script =
            build_detached_cancel_script(&meta2, CancelSignal::Term, true).unwrap();
        let co = Command::new("/bin/sh")
            .arg("-c")
            .arg(&cancel_script)
            .output()
            .unwrap();
        assert!(
            parse_killed_confirmed(&String::from_utf8_lossy(&co.stdout)),
            "cancel script must confirm process group termination: {}",
            String::from_utf8_lossy(&co.stdout)
        );

        // ── 场景 3：Watchdog 1s 超时（trap '' TERM 防自杀）→ 准确落盘 timed_out ──
        let launcher_to = build_detached_launcher_script(Some(1));
        let mut child3 = Command::new("/bin/sh")
            .arg("-c")
            .arg(&launcher_to)
            .env("TMPDIR", tmp_base.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child3
            .stdin
            .take()
            .unwrap()
            .write_all(b"sleep 30\n")
            .unwrap();
        let out3 = child3.wait_with_output().unwrap();
        assert!(out3.status.success());
        let meta3 = parse_detached_launch_output(&String::from_utf8_lossy(&out3.stdout)).unwrap();

        let mut to_res = None;
        for _ in 0..40 {
            let probe_script = build_detached_probe_script(&meta3, None);
            let po = Command::new("/bin/sh")
                .arg("-c")
                .arg(&probe_script)
                .output()
                .unwrap();
            let parsed = parse_detached_probe_output(&String::from_utf8_lossy(&po.stdout), None).unwrap();
            if parsed.status.is_terminal() {
                to_res = Some(parsed);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let tr = to_res.expect("watchdog must terminate sleeping detached command");
        assert_eq!(tr.status, JobStatus::TimedOut);

        // ── 场景 4（红队 CONC-B1 回归）：用户脚本忽略 SIGTERM → force=false 必须诚实报 StillAlive，
        //    绝不假阳性 KILLED_CONFIRMED=1；随后 force=true 升级 SIGKILL 真消灭进程组！ ──
        let mut child4 = Command::new("/bin/sh")
            .arg("-c")
            .arg(&launcher)
            .env("TMPDIR", tmp_base.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child4
            .stdin
            .take()
            .unwrap()
            .write_all(b"trap '' TERM\necho ready\nsleep 30\n")
            .unwrap();
        let out4 = child4.wait_with_output().unwrap();
        assert!(out4.status.success());
        let meta4 = parse_detached_launch_output(&String::from_utf8_lossy(&out4.stdout)).unwrap();
        // 等待子 shell 注册好 trap '' TERM（输出 ready）
        for _ in 0..40 {
            if std::fs::read_to_string(std::path::Path::new(&meta4.remote_dir).join("stdout.log"))
                .unwrap_or_default()
                .contains("ready")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let cancel_soft = build_detached_cancel_script(&meta4, CancelSignal::Term, false).unwrap();
        let co_soft = Command::new("/bin/sh").arg("-c").arg(&cancel_soft).output().unwrap();
        assert_eq!(
            parse_detached_cancel_outcome(&String::from_utf8_lossy(&co_soft.stdout)),
            DetachedCancelOutcome::StillAlive,
            "ignoring SIGTERM with force=false must NOT false-positive as Confirmed: {}",
            String::from_utf8_lossy(&co_soft.stdout)
        );
        let cancel_hard = build_detached_cancel_script(&meta4, CancelSignal::Term, true).unwrap();
        let co_hard = Command::new("/bin/sh").arg("-c").arg(&cancel_hard).output().unwrap();
        assert_eq!(
            parse_detached_cancel_outcome(&String::from_utf8_lossy(&co_hard.stdout)),
            DetachedCancelOutcome::Confirmed,
            "force=true must escalate to SIGKILL and terminate the entire process group"
        );

        // ── 场景 5（红队 SEC-M1 回归）：目录消失或 pgid 不匹配时必须拒发信号并返回 DirMismatch ──
        let mut fake_meta = meta4.clone();
        fake_meta.pid = 999_999;
        let cancel_mismatch = build_detached_cancel_script(&fake_meta, CancelSignal::Kill, true).unwrap();
        let co_mis = Command::new("/bin/sh").arg("-c").arg(&cancel_mismatch).output().unwrap();
        assert_eq!(
            parse_detached_cancel_outcome(&String::from_utf8_lossy(&co_mis.stdout)),
            DetachedCancelOutcome::DirMismatch
        );

        // ── 场景 6（红队 Major #1 回归）：带 timeout=30 的快速命令完成后，进程组内不得残留任何孤儿 sleep！ ──
        let launcher_to30 = build_detached_launcher_script(Some(30));
        let mut child6 = Command::new("/bin/sh")
            .arg("-c")
            .arg(&launcher_to30)
            .env("TMPDIR", tmp_base.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child6
            .stdin
            .take()
            .unwrap()
            .write_all(b"echo fast-with-timeout\n")
            .unwrap();
        let out6 = child6.wait_with_output().unwrap();
        assert!(out6.status.success());
        let meta6 = parse_detached_launch_output(&String::from_utf8_lossy(&out6.stdout)).unwrap();
        assert!(meta6.process_group_isolated, "test env should isolate pgrp");
        // 等待作业结束并确认整个进程组（含 watchdog 与 sleep 30）完全清零！
        let mut group_dead = false;
        for _ in 0..40 {
            let check = Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("kill -0 -{} 2>/dev/null", meta6.pgid))
                .status()
                .unwrap();
            if !check.success() {
                group_dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            group_dead,
            "fast detached job with timeout=30 must NOT leak orphan sleep inside pgrp -{}",
            meta6.pgid
        );

        // ── 场景 7（红队 Major #1 回归）：带 timeout=30 的 sleep 60 用 TERM(force=false) 取消，
        //    必须迅速返回 Confirmed（不能被忽略 SIGTERM 的 sleep 30 卡成 StillAlive）！ ──
        let mut child7 = Command::new("/bin/sh")
            .arg("-c")
            .arg(&launcher_to30)
            .env("TMPDIR", tmp_base.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child7
            .stdin
            .take()
            .unwrap()
            .write_all(b"sleep 60\n")
            .unwrap();
        let out7 = child7.wait_with_output().unwrap();
        assert!(out7.status.success());
        let meta7 = parse_detached_launch_output(&String::from_utf8_lossy(&out7.stdout)).unwrap();
        let cancel_term_only = build_detached_cancel_script(&meta7, CancelSignal::Term, false).unwrap();
        let co7 = Command::new("/bin/sh").arg("-c").arg(&cancel_term_only).output().unwrap();
        assert_eq!(
            parse_detached_cancel_outcome(&String::from_utf8_lossy(&co7.stdout)),
            DetachedCancelOutcome::Confirmed,
            "TERM(force=false) on timed detached job must kill both user sleep and watchdog sleep: {}",
            String::from_utf8_lossy(&co7.stdout)
        );
    }
}
