mod common;
use common::test_server;

// slice 3（slice3-open_sftp-single-stream）集成测试。
//
// 验证 `sftp_transfer` 的单流顺序 SFTP 传输（N=1 路径）：
//   * `open_sftp(mgr, session_id)` 能在已建立的会话上开 sftp 子系统并建 `SftpSession`；
//   * `upload_sftp` / `download_sftp` 在文件 < 阈值时走单 File 句柄顺序读写；
//   * 小文件上传 → 下载 round-trip 字节一致、大小一致；
//   * 进度回调被调用、终值等于总字节数；取消标志生效。
//
// 测试不构造 Tauri `AppHandle`（参考现有集成测试约定）：传输核心接受进度回调闭包，
// 由本测试直接驱动，绕过事件层。会话经 `connect_authenticated` 建立后插入真实
// `SessionManager`，使 `open_sftp` 走与生产一致的「短暂持锁 → channel_open_session」路径。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use catio_lib::ssh::conn::{connect_authenticated, AuthMethod, ConnectArgs};
use catio_lib::ssh::manager::{Session, SessionManager};
use catio_lib::ssh::sftp::{download_stream, upload_stream};
use catio_lib::ssh::sftp_transfer::{
    download_dispatch, download_sftp, download_sftp_segmented, open_sftp, plan_segments,
    upload_dispatch, upload_sftp, upload_sftp_segmented, SEGMENT_THRESHOLD,
};

/// 连接测试服并把会话以 "sess-1" 插入一个新建的 `SessionManager`，返回 manager。
async fn manager_with_session(addr: std::net::SocketAddr) -> SessionManager {
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let (handle, _fp, forwarded, jump) = connect_authenticated(&args).await.expect("connect");
    let mgr = SessionManager::default();
    let sess = Session {
        handle,
        host: addr.ip().to_string(),
        user: test_server::TEST_USER.into(),
        terms: HashMap::new(),
        forwarded,
        _jump: jump,
    };
    mgr.insert("sess-1".into(), sess).await;
    mgr
}

/// 小文件（< 8 MiB 阈值）上传 → 下载 round-trip：字节一致、大小一致、进度终值正确。
#[tokio::test]
async fn small_file_upload_download_round_trip() {
    let root = std::env::temp_dir().join(format!("catio-xfer-rt-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 准备本地源文件（64 KiB，跨多个 CHUNK，且 < 阈值走单流）。
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    let src = root.join("src.bin");
    std::fs::write(&src, &payload).unwrap();
    let total = payload.len() as u64;

    // ── 上传 ──
    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp for upload");
    let cancel = Arc::new(AtomicBool::new(false));
    let up_done = Arc::new(AtomicU64::new(0));
    let up_done_cb = up_done.clone();
    let remote = "remote.bin";
    let cancelled = upload_sftp(
        &sftp,
        src.to_str().unwrap(),
        remote,
        total,
        cancel.clone(),
        move |done| up_done_cb.store(done, Ordering::Relaxed),
    )
    .await
    .expect("upload ok");
    assert!(!cancelled, "未取消应正常完成");
    assert_eq!(up_done.load(Ordering::Relaxed), total, "上传进度终值应为总字节数");

    // 远端文件大小应等于本地大小。
    let remote_size = std::fs::metadata(root.join(remote)).unwrap().len();
    assert_eq!(remote_size, total, "远端文件大小应与源一致");

    // ── 下载 ──
    let sftp2 = open_sftp(&mgr, "sess-1").await.expect("open sftp for download");
    let dst = root.join("dst.bin");
    let dn_done = Arc::new(AtomicU64::new(0));
    let dn_done_cb = dn_done.clone();
    let cancel2 = Arc::new(AtomicBool::new(false));
    let cancelled = download_sftp(
        &sftp2,
        remote,
        dst.to_str().unwrap(),
        total,
        cancel2.clone(),
        move |done| dn_done_cb.store(done, Ordering::Relaxed),
    )
    .await
    .expect("download ok");
    assert!(!cancelled, "未取消应正常完成");
    assert_eq!(dn_done.load(Ordering::Relaxed), total, "下载进度终值应为总字节数");

    // 字节一致。
    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got, payload, "下载内容应与源文件逐字节一致");

    let _ = std::fs::remove_dir_all(&root);
}

/// 取消标志在传输前置位 → 下载应返回 Ok(true) 且清理半成品本地文件。
#[tokio::test]
async fn download_respects_cancel_flag() {
    let root = std::env::temp_dir().join(format!("catio-xfer-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 远端准备一个文件。
    let payload: Vec<u8> = vec![0x5Au8; 32 * 1024];
    let remote = "tocancel.bin";
    std::fs::write(root.join(remote), &payload).unwrap();
    let total = payload.len() as u64;

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let dst = root.join("dst-cancel.bin");
    let cancel = Arc::new(AtomicBool::new(true)); // 预先置位
    let cancelled = download_sftp(
        &sftp,
        remote,
        dst.to_str().unwrap(),
        total,
        cancel,
        |_done| {},
    )
    .await
    .expect("download returns ok(true) on cancel");
    assert!(cancelled, "预置取消标志应使下载返回 Ok(true)");
    assert!(!dst.exists(), "取消后半成品本地文件应被清理");

    let _ = std::fs::remove_dir_all(&root);
}

// ─── slice 4（slice4-segmented-download）集成测试 ────────────────────────────
//
// 验证 `download_sftp_segmented`：用 plan_segments 分多段、各段独立 File 句柄并行
// seek/读写、本地 set_len 预占位、共享 done 聚合进度、共享 cancel 处置。

/// 多 MB 文件（> MIN_SEG_SIZE，触发多段）分段下载：字节一致、大小一致、进度终值正确。
#[tokio::test]
async fn segmented_download_multi_mb_round_trip() {
    let root = std::env::temp_dir().join(format!("catio-seg-dl-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 远端准备 3 MiB + 1234 字节文件：plan_segments 应给出多段（ceil(3MiB/1MiB)=4，取 4 段）。
    let total_usize = 3 * 1024 * 1024 + 1234;
    let payload: Vec<u8> = (0..total_usize).map(|i| (i % 251) as u8).collect();
    let remote = "big.bin";
    std::fs::write(root.join(remote), &payload).unwrap();
    let total = payload.len() as u64;

    // 前置：确认该大小确实被分成多段（否则测的不是分段路径）。
    assert!(plan_segments(total).len() >= 2, "测试负载应触发多段");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let dst = root.join("big-dst.bin");
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let done_cb = done.clone();
    let cancelled = download_sftp_segmented(
        Arc::new(sftp),
        remote,
        dst.to_str().unwrap(),
        total,
        cancel,
        move |d| {
            // 进度单调不减、不超过 total。
            done_cb.store(d, Ordering::Relaxed);
        },
    )
    .await
    .expect("segmented download ok");
    assert!(!cancelled, "未取消应正常完成");
    assert_eq!(done.load(Ordering::Relaxed), total, "进度终值应为总字节数");

    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got.len() as u64, total, "下载文件大小应与源一致");
    assert_eq!(got, payload, "分段下载内容应与源逐字节一致");

    let _ = std::fs::remove_dir_all(&root);
}

/// 预置取消标志 → 分段下载返回 Ok(true) 且清理本地半成品文件。
#[tokio::test]
async fn segmented_download_respects_cancel_flag() {
    let root = std::env::temp_dir().join(format!("catio-seg-dl-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    let total_usize = 3 * 1024 * 1024;
    let payload: Vec<u8> = vec![0x33u8; total_usize];
    let remote = "big-cancel.bin";
    std::fs::write(root.join(remote), &payload).unwrap();
    let total = payload.len() as u64;

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let dst = root.join("big-cancel-dst.bin");
    let cancel = Arc::new(AtomicBool::new(true)); // 预先置位
    let cancelled = download_sftp_segmented(
        Arc::new(sftp),
        remote,
        dst.to_str().unwrap(),
        total,
        cancel,
        |_d| {},
    )
    .await
    .expect("segmented download returns ok(true) on cancel");
    assert!(cancelled, "预置取消标志应使分段下载返回 Ok(true)");
    assert!(!dst.exists(), "取消后本地半成品文件应被清理");

    let _ = std::fs::remove_dir_all(&root);
}

// ─── slice 5（slice5-segmented-upload）集成测试 ──────────────────────────────
//
// 验证 `upload_sftp_segmented`（设计文档 §5.3）：先 CREATE|TRUNCATE|WRITE 建/清空远端
// 并立即关闭，再 plan_segments 分多段、各段独立本地/远端 File 句柄并行 seek 到 offset、
// 循环本地读/远端写；共享 done 聚合进度、共享 cancel 处置；取消/失败删除远端半成品。

/// 多 MB 文件（> MIN_SEG_SIZE，触发多段）分段上传：经测试服落盘校验字节一致、大小一致、
/// 进度终值正确；再用 download_sftp_segmented 取回二次校验 round-trip。
#[tokio::test]
async fn segmented_upload_multi_mb_round_trip() {
    let root = std::env::temp_dir().join(format!("catio-seg-ul-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 本地准备 3 MiB + 1234 字节文件：plan_segments 应给出多段。
    let total_usize = 3 * 1024 * 1024 + 1234;
    let payload: Vec<u8> = (0..total_usize).map(|i| (i % 251) as u8).collect();
    let src = root.join("seg-src.bin");
    std::fs::write(&src, &payload).unwrap();
    let total = payload.len() as u64;

    // 前置：确认该大小确实被分成多段（否则测的不是分段路径）。
    assert!(plan_segments(total).len() >= 2, "测试负载应触发多段");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp for upload");
    let remote = "seg-remote.bin";
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let done_cb = done.clone();
    let cancelled = upload_sftp_segmented(
        Arc::new(sftp),
        src.to_str().unwrap(),
        remote,
        total,
        cancel,
        move |d| {
            done_cb.store(d, Ordering::Relaxed);
        },
    )
    .await
    .expect("segmented upload ok");
    assert!(!cancelled, "未取消应正常完成");
    assert_eq!(done.load(Ordering::Relaxed), total, "上传进度终值应为总字节数");

    // 经测试服文件系统直接校验远端落盘内容。
    let landed = std::fs::read(root.join(remote)).unwrap();
    assert_eq!(landed.len() as u64, total, "远端文件大小应与源一致");
    assert_eq!(landed, payload, "分段上传落盘内容应与源逐字节一致");

    // 再 round-trip 下载二次校验。
    let sftp2 = open_sftp(&mgr, "sess-1").await.expect("open sftp for download");
    let dst = root.join("seg-dst.bin");
    let cancel2 = Arc::new(AtomicBool::new(false));
    let cancelled = download_sftp_segmented(
        Arc::new(sftp2),
        remote,
        dst.to_str().unwrap(),
        total,
        cancel2,
        |_d| {},
    )
    .await
    .expect("download back ok");
    assert!(!cancelled);
    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got, payload, "上传后下载取回应与源逐字节一致");

    let _ = std::fs::remove_dir_all(&root);
}

/// 预置取消标志 → 分段上传返回 Ok(true) 且清理远端半成品文件。
#[tokio::test]
async fn segmented_upload_respects_cancel_flag() {
    let root = std::env::temp_dir().join(format!("catio-seg-ul-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    let total_usize = 3 * 1024 * 1024;
    let payload: Vec<u8> = vec![0x7Eu8; total_usize];
    let src = root.join("seg-cancel-src.bin");
    std::fs::write(&src, &payload).unwrap();
    let total = payload.len() as u64;

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let remote = "seg-cancel-remote.bin";
    let cancel = Arc::new(AtomicBool::new(true)); // 预先置位
    let cancelled = upload_sftp_segmented(
        Arc::new(sftp),
        src.to_str().unwrap(),
        remote,
        total,
        cancel,
        |_d| {},
    )
    .await
    .expect("segmented upload returns ok(true) on cancel");
    assert!(cancelled, "预置取消标志应使分段上传返回 Ok(true)");
    assert!(
        !root.join(remote).exists(),
        "取消后远端半成品文件应被清理"
    );

    let _ = std::fs::remove_dir_all(&root);
}

// ─── 传输中（进行中）取消 → 终态 cancelled 集成测试 ──────────────────────────
//
// 上面两个 *_respects_cancel_flag 用例在传输**前**预置 cancel，仅覆盖立即返回。
// 这里覆盖「传输进行中」翻转 cancel 的时序：在首个进度回调（跨 PROGRESS_STEP 256 KiB）
// 里置位 cancel，使各段在后续 CHUNK 检查时停下；join 后无 first_err、cancel 为真 →
// 返回 Ok(true)（= 命令层 dispatch_outcome 的 cancelled 终态），并清理半成品。

/// 传输进行中翻转 cancel → 分段下载返回 Ok(true) 且清理本地半成品（终态 cancelled）。
#[tokio::test]
async fn segmented_download_cancel_in_flight_returns_cancelled() {
    let root =
        std::env::temp_dir().join(format!("catio-seg-dl-inflight-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 足够大（远超 PROGRESS_STEP）以保证在完成前必有进度回调可翻转 cancel。
    let total_usize = 4 * 1024 * 1024;
    let payload: Vec<u8> = vec![0x41u8; total_usize];
    let remote = "inflight.bin";
    std::fs::write(root.join(remote), &payload).unwrap();
    let total = payload.len() as u64;
    assert!(plan_segments(total).len() >= 2, "应触发多段");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let dst = root.join("inflight-dst.bin");
    let cancel = Arc::new(AtomicBool::new(false)); // 传输前未取消
    let cancel_cb = cancel.clone();
    let cancelled = download_sftp_segmented(
        Arc::new(sftp),
        remote,
        dst.to_str().unwrap(),
        total,
        cancel,
        move |_d| {
            // 进度推进到任一 PROGRESS_STEP 边界时翻转 cancel：模拟传输中用户点取消。
            cancel_cb.store(true, Ordering::Relaxed);
        },
    )
    .await
    .expect("in-flight cancel 应返回 Ok(true) 而非 Err");
    assert!(cancelled, "传输中翻转 cancel 应使分段下载返回 Ok(true)（cancelled）");
    assert!(!dst.exists(), "in-flight 取消后本地半成品应被清理");

    let _ = std::fs::remove_dir_all(&root);
}

/// 传输进行中翻转 cancel → 分段上传返回 Ok(true) 且清理远端半成品（终态 cancelled）。
#[tokio::test]
async fn segmented_upload_cancel_in_flight_returns_cancelled() {
    let root =
        std::env::temp_dir().join(format!("catio-seg-ul-inflight-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    let total_usize = 4 * 1024 * 1024;
    let payload: Vec<u8> = vec![0x42u8; total_usize];
    let src = root.join("inflight-src.bin");
    std::fs::write(&src, &payload).unwrap();
    let total = payload.len() as u64;
    assert!(plan_segments(total).len() >= 2, "应触发多段");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let remote = "inflight-remote.bin";
    let cancel = Arc::new(AtomicBool::new(false)); // 传输前未取消
    let cancel_cb = cancel.clone();
    let cancelled = upload_sftp_segmented(
        Arc::new(sftp),
        src.to_str().unwrap(),
        remote,
        total,
        cancel,
        move |_d| {
            cancel_cb.store(true, Ordering::Relaxed);
        },
    )
    .await
    .expect("in-flight cancel 应返回 Ok(true) 而非 Err");
    assert!(cancelled, "传输中翻转 cancel 应使分段上传返回 Ok(true)（cancelled）");
    assert!(
        !root.join(remote).exists(),
        "in-flight 取消后远端半成品应被清理"
    );

    let _ = std::fs::remove_dir_all(&root);
}

// ─── size-mismatch 防截断（高优正确性修复）集成测试 ───────────────────────────
//
// 分段路径按 caller 传入的 `total` 切段，各段只读 len 字节。若真实远端/本地文件大于
// `total`（stat 输出异常、文件在 stat 与传输间被改写变大等），各段读满 len 即停、
// never 触发 EOF，最终 set_len(total) 的本地文件/落盘远端文件比真实源短、内容被静默
// 截断却返回 Ok(false)（成功）。修复后：分段完成应校验真实源大小 == total，不等则报错。

/// 远端真实文件大于声明 `total` → 分段下载应报错（防止本地被静默截断为 total）。
#[tokio::test]
async fn segmented_download_errors_when_remote_larger_than_total() {
    let root = std::env::temp_dir().join(format!("catio-seg-dl-trunc-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 真实远端文件 3 MiB + 4096，但 caller 只声明 3 MiB（少 4096，模拟 stat 给小了）。
    let real_usize = 3 * 1024 * 1024 + 4096;
    let payload: Vec<u8> = (0..real_usize).map(|i| (i % 251) as u8).collect();
    let remote = "trunc.bin";
    std::fs::write(root.join(remote), &payload).unwrap();
    let declared_total = (3 * 1024 * 1024) as u64;
    assert!(plan_segments(declared_total).len() >= 2, "应触发多段");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let dst = root.join("trunc-dst.bin");
    let cancel = Arc::new(AtomicBool::new(false));
    let res = download_sftp_segmented(
        Arc::new(sftp),
        remote,
        dst.to_str().unwrap(),
        declared_total,
        cancel,
        |_d| {},
    )
    .await;
    assert!(
        res.is_err(),
        "真实远端大于声明 total 时分段下载应报错，而非静默截断报成功"
    );
    assert!(!dst.exists(), "报错后本地半成品应被清理");

    let _ = std::fs::remove_dir_all(&root);
}

/// 本地真实文件大于声明 `total` → 分段上传应报错（防止远端被静默截断为 total）。
#[tokio::test]
async fn segmented_upload_errors_when_local_larger_than_total() {
    let root = std::env::temp_dir().join(format!("catio-seg-ul-trunc-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 真实本地文件 3 MiB + 4096，但 caller 只声明 3 MiB。
    let real_usize = 3 * 1024 * 1024 + 4096;
    let payload: Vec<u8> = (0..real_usize).map(|i| (i % 251) as u8).collect();
    let src = root.join("trunc-src.bin");
    std::fs::write(&src, &payload).unwrap();
    let declared_total = (3 * 1024 * 1024) as u64;
    assert!(plan_segments(declared_total).len() >= 2, "应触发多段");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let remote = "trunc-remote.bin";
    let cancel = Arc::new(AtomicBool::new(false));
    let res = upload_sftp_segmented(
        Arc::new(sftp),
        src.to_str().unwrap(),
        remote,
        declared_total,
        cancel,
        |_d| {},
    )
    .await;
    assert!(
        res.is_err(),
        "真实本地大于声明 total 时分段上传应报错，而非静默截断报成功"
    );
    assert!(
        !root.join(remote).exists(),
        "报错后远端半成品应被清理"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 服务端 stat 省略可选 size 属性（合规行为）→ 远端内容已完整正确下载，分段下载的
/// 防截断校验**不得**因 `metadata().len()` 把 size-less ATTRS 当作 0 而误删正确文件。
/// 复现高优 bug：size-less 服务端上正常下载会被误判失败并删档。
#[tokio::test]
async fn segmented_download_succeeds_when_server_omits_stat_size() {
    let root =
        std::env::temp_dir().join(format!("catio-seg-dl-nosize-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root_stat_omit_size(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 远端 3 MiB + 1234 字节，触发多段；server stat 不返回 size。
    let total_usize = 3 * 1024 * 1024 + 1234;
    let payload: Vec<u8> = (0..total_usize).map(|i| (i % 251) as u8).collect();
    let remote = "nosize.bin";
    std::fs::write(root.join(remote), &payload).unwrap();
    let total = payload.len() as u64;
    assert!(plan_segments(total).len() >= 2, "应触发多段");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp");
    let dst = root.join("nosize-dst.bin");
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled = download_sftp_segmented(
        Arc::new(sftp),
        remote,
        dst.to_str().unwrap(),
        total,
        cancel,
        |_d| {},
    )
    .await
    .expect("size-less 服务端上正常下载不应被误判为失败");
    assert!(!cancelled, "未取消应正常完成");

    // 文件必须存在且逐字节一致，不能被防截断校验误删。
    let got = std::fs::read(&dst).expect("下载文件应存在，未被误删");
    assert_eq!(got, payload, "size-less 服务端上下载内容仍应逐字节一致");

    let _ = std::fs::remove_dir_all(&root);
}

// ─── slice 6（slice6-wire-commands-fallback）集成测试 ────────────────────────
//
// 验证命令层分发核心 `upload_dispatch` / `download_dispatch`：按文件大小在「分段并行」
// 与「单流顺序」SFTP 路径间分发（≥ SEGMENT_THRESHOLD 走分段，< 阈值走单流）；
// 以及回退信号 `open_sftp` 在服务端拒绝 sftp 子系统时返回 Err（命令层据此回退 exec）。

/// 大文件（≥ SEGMENT_THRESHOLD）经 `upload_dispatch` → `download_dispatch` round-trip：
/// 走分段路径，字节一致、大小一致、进度终值正确。
#[tokio::test]
async fn dispatch_large_file_round_trip() {
    let root = std::env::temp_dir().join(format!("catio-disp-lg-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 8 MiB + 4096：≥ 阈值，dispatch 应走分段（plan_segments 给出多段）。
    let total_usize = SEGMENT_THRESHOLD as usize + 4096;
    let payload: Vec<u8> = (0..total_usize).map(|i| (i % 251) as u8).collect();
    let src = root.join("disp-lg-src.bin");
    std::fs::write(&src, &payload).unwrap();
    let total = payload.len() as u64;
    assert!(total >= SEGMENT_THRESHOLD, "应触发分段路径");
    assert!(plan_segments(total).len() >= 2, "大文件应分多段");

    // 上传 via dispatch。
    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp for upload");
    let remote = "disp-lg-remote.bin";
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let done_cb = done.clone();
    let cancelled = upload_dispatch(
        Arc::new(sftp),
        src.to_str().unwrap(),
        remote,
        total,
        cancel,
        move |d| done_cb.store(d, Ordering::Relaxed),
    )
    .await
    .expect("dispatch upload ok");
    assert!(!cancelled);
    assert_eq!(done.load(Ordering::Relaxed), total, "上传进度终值应为总字节数");

    let landed = std::fs::read(root.join(remote)).unwrap();
    assert_eq!(landed, payload, "dispatch 上传落盘应与源逐字节一致");

    // 下载 via dispatch。
    let sftp2 = open_sftp(&mgr, "sess-1").await.expect("open sftp for download");
    let dst = root.join("disp-lg-dst.bin");
    let cancel2 = Arc::new(AtomicBool::new(false));
    let done2 = Arc::new(AtomicU64::new(0));
    let done2_cb = done2.clone();
    let cancelled = download_dispatch(
        Arc::new(sftp2),
        remote,
        dst.to_str().unwrap(),
        total,
        cancel2,
        move |d| done2_cb.store(d, Ordering::Relaxed),
    )
    .await
    .expect("dispatch download ok");
    assert!(!cancelled);
    assert_eq!(done2.load(Ordering::Relaxed), total, "下载进度终值应为总字节数");
    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got, payload, "dispatch 下载取回应与源逐字节一致");

    let _ = std::fs::remove_dir_all(&root);
}

/// 小文件（< SEGMENT_THRESHOLD）经 `upload_dispatch` → `download_dispatch` round-trip：
/// 走单流路径，字节一致、大小一致。
#[tokio::test]
async fn dispatch_small_file_round_trip() {
    let root = std::env::temp_dir().join(format!("catio-disp-sm-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 64 KiB：< 阈值，dispatch 应走单流。
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    let src = root.join("disp-sm-src.bin");
    std::fs::write(&src, &payload).unwrap();
    let total = payload.len() as u64;
    assert!(total < SEGMENT_THRESHOLD, "应触发单流路径");

    let sftp = open_sftp(&mgr, "sess-1").await.expect("open sftp for upload");
    let remote = "disp-sm-remote.bin";
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let done_cb = done.clone();
    let cancelled = upload_dispatch(
        Arc::new(sftp),
        src.to_str().unwrap(),
        remote,
        total,
        cancel,
        move |d| done_cb.store(d, Ordering::Relaxed),
    )
    .await
    .expect("dispatch upload ok");
    assert!(!cancelled);
    assert_eq!(done.load(Ordering::Relaxed), total);

    let sftp2 = open_sftp(&mgr, "sess-1").await.expect("open sftp for download");
    let dst = root.join("disp-sm-dst.bin");
    let cancel2 = Arc::new(AtomicBool::new(false));
    let cancelled = download_dispatch(
        Arc::new(sftp2),
        remote,
        dst.to_str().unwrap(),
        total,
        cancel2,
        |_d| {},
    )
    .await
    .expect("dispatch download ok");
    assert!(!cancelled);
    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got, payload, "小文件 dispatch round-trip 应逐字节一致");

    let _ = std::fs::remove_dir_all(&root);
}

/// 服务端拒绝 sftp 子系统（模拟 ESXi ash）→ `open_sftp` 返回 Err。命令层据此回退
/// 到 exec + base64（回退分支由命令层覆盖；此处验证触发回退的信号）。
#[tokio::test]
async fn open_sftp_errors_when_subsystem_rejected() {
    let root = std::env::temp_dir().join(format!("catio-nosftp-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_no_sftp(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    let res = open_sftp(&mgr, "sess-1").await;
    assert!(
        res.is_err(),
        "服务端拒绝 sftp 子系统时 open_sftp 应返回 Err（触发命令层回退）"
    );

    let _ = std::fs::remove_dir_all(&root);
}

// ─── exec + base64 回退**端到端**集成测试 ────────────────────────────────────
//
// 上一个用例只验证「触发回退的信号」（open_sftp 返 Err）。这里端到端跑通回退分支本身：
// 在 no_sftp 服务端（拒绝 sftp 子系统、但真实执行 base64 命令）上，开 exec channel 跑
// `base64 -d > 'path'`（上传）/ `base64 'path'`（下载），直接驱动命令层回退所调用的
// `upload_stream` / `download_stream`，断言 base64 流式传输 round-trip 字节一致。
// 覆盖 sftp.rs 回退分支里 upload_stream/download_stream 的真实读写、进度回调、wait_exit。

/// 在 no_sftp 服务端上开一条 exec channel 并下发命令（复刻 sftp.rs 的 open_exec_channel）。
async fn open_exec(
    handle: &russh::client::Handle<catio_lib::ssh::conn::ClientHandler>,
    cmd: &str,
) -> russh::Channel<russh::client::Msg> {
    let channel = handle.channel_open_session().await.expect("open channel");
    channel.exec(true, cmd.to_string()).await.expect("exec");
    channel
}

/// exec + base64 回退端到端：先 `open_sftp` 确认 Err（触发回退），再经 exec 通道用
/// `upload_stream` 上传、`download_stream` 下载，断言 round-trip 字节一致、进度终值正确。
#[tokio::test]
async fn exec_base64_fallback_round_trip_end_to_end() {
    let root =
        std::env::temp_dir().join(format!("catio-fallback-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_no_sftp(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 触发回退的前提：sftp 子系统不可用。
    assert!(
        open_sftp(&mgr, "sess-1").await.is_err(),
        "no_sftp 服务端 open_sftp 应失败，命令层据此走 exec + base64 回退"
    );

    // 单独连一条会话拿 russh handle 开 exec channel（mgr 内 handle 在锁后）。
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let (handle, _fp, _fwd, _jmp) = connect_authenticated(&args).await.expect("connect");

    // 跨多个 48KiB CHUNK 的负载，含非整块尾巴，考验 base64 分块编码/解码与进度节流。
    let payload: Vec<u8> = (0..130 * 1024).map(|i| (i % 251) as u8).collect();
    let src = root.join("fb-src.bin");
    std::fs::write(&src, &payload).unwrap();
    let total = payload.len() as u64;

    // ── 上传回退：base64 -d > 'remote' ──
    let remote = "fb-remote.bin";
    let up_ch = open_exec(&handle, &format!("base64 -d > '{remote}'")).await;
    let up_done = Arc::new(AtomicU64::new(0));
    let up_cb = up_done.clone();
    let cancelled = upload_stream(
        up_ch,
        src.to_str().unwrap(),
        total,
        Arc::new(AtomicBool::new(false)),
        move |d| up_cb.store(d, Ordering::Relaxed),
    )
    .await
    .expect("fallback upload_stream ok");
    assert!(!cancelled, "未取消应正常完成");
    assert_eq!(up_done.load(Ordering::Relaxed), total, "上传进度终值应为总字节数");

    // 经测试服文件系统直接校验远端落盘内容。
    let landed = std::fs::read(root.join(remote)).expect("远端落盘文件应存在");
    assert_eq!(landed, payload, "exec + base64 上传落盘应与源逐字节一致");

    // ── 下载回退：base64 'remote' ──
    let dn_ch = open_exec(&handle, &format!("base64 '{remote}'")).await;
    let dst = root.join("fb-dst.bin");
    let dn_done = Arc::new(AtomicU64::new(0));
    let dn_cb = dn_done.clone();
    let cancelled = download_stream(
        dn_ch,
        dst.to_str().unwrap(),
        Arc::new(AtomicBool::new(false)),
        move |d| dn_cb.store(d, Ordering::Relaxed),
    )
    .await
    .expect("fallback download_stream ok");
    assert!(!cancelled, "未取消应正常完成");
    assert_eq!(dn_done.load(Ordering::Relaxed), total, "下载进度终值应为总字节数");

    let got = std::fs::read(&dst).unwrap();
    assert_eq!(got, payload, "exec + base64 下载取回应与源逐字节一致");

    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();
    let _ = std::fs::remove_dir_all(&root);
}

// ─── M1-A 专项回归：防空文件、原子上传、软链保护、严格写入与无锁健康态 ───────

struct TestNoopSink;
impl catio_lib::events::EventSink for TestNoopSink {
    fn emit(&self, _topic: &str, _payload: serde_json::Value) {}
}

fn noop_sink() -> Arc<dyn catio_lib::events::EventSink> {
    Arc::new(TestNoopSink)
}

#[tokio::test]
async fn download_missing_and_dir_leave_no_empty_local_file() {
    use catio_lib::ssh::sftp::download_blocking_cancellable;
    let sink = noop_sink();

    // 1) SFTP 正常模式：不存在文件 & 目录都必须报错，且不得留下本地 0 字节文件或 .part 文件。
    let root = std::env::temp_dir().join(format!("catio-dl-guard-sftp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("subdir")).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    let dst_missing = root.join("should-not-exist-1.bin");
    let err = download_blocking_cancellable(
        &mgr,
        "sess-1",
        "no-such-file.txt",
        dst_missing.to_str().unwrap(),
        &sink,
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect_err("downloading missing remote file must error");
    assert!(
        !dst_missing.exists(),
        "missing remote file must NOT leave empty local file (err={err})"
    );

    let dst_dir = root.join("should-not-exist-dir.bin");
    let err_dir = download_blocking_cancellable(
        &mgr,
        "sess-1",
        "subdir",
        dst_dir.to_str().unwrap(),
        &sink,
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect_err("downloading a directory must error");
    assert!(
        !dst_dir.exists(),
        "downloading a directory must NOT leave empty local file (err={err_dir})"
    );
    let _ = std::fs::remove_dir_all(&root);

    // 2) no_sftp 回退模式：不存在文件同样报错且不留本地文件。
    let root2 = std::env::temp_dir().join(format!("catio-dl-guard-nosftp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root2);
    std::fs::create_dir_all(&root2).unwrap();
    let addr2 = test_server::start_no_sftp(root2.clone()).await;
    let mgr2 = manager_with_session(addr2).await;

    let dst_missing2 = root2.join("should-not-exist-2.bin");
    let err2 = download_blocking_cancellable(
        &mgr2,
        "sess-1",
        "no-such-file-2.txt",
        dst_missing2.to_str().unwrap(),
        &sink,
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect_err("no_sftp downloading missing remote file must error");
    assert!(
        !dst_missing2.exists(),
        "no_sftp missing download must NOT leave empty local file (err={err2})"
    );
    let _ = std::fs::remove_dir_all(&root2);
}

#[tokio::test]
async fn download_stat_omit_size_and_atomic_part_cleanup() {
    use catio_lib::ssh::sftp::download_blocking_cancellable;
    let sink = noop_sink();

    let root = std::env::temp_dir().join(format!("catio-dl-nosize-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let payload = b"proc-like dynamic payload without stat size\n";
    std::fs::write(root.join("dynamic.txt"), payload).unwrap();

    let addr = test_server::start_with_root_stat_omit_size(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    let dst = root.join("local-dynamic.txt");
    let bytes = download_blocking_cancellable(
        &mgr,
        "sess-1",
        "dynamic.txt",
        dst.to_str().unwrap(),
        &sink,
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("stat-omit-size download should succeed");
    assert_eq!(bytes, payload.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    // 确认无残留 .catio.part 文件。
    for entry in std::fs::read_dir(&root).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.contains(".catio.part."),
            "leftover local .part file found: {name}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn upload_atomic_round_trip_and_zero_byte_file() {
    use catio_lib::ssh::sftp::upload_blocking_with_outcome;
    let sink = noop_sink();

    let root = std::env::temp_dir().join(format!("catio-up-atomic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 正常文件应走原子临时文件 + rename（atomic = true）。
    let src = root.join("src.txt");
    std::fs::write(&src, b"hello atomic upload").unwrap();
    let remote = root.join("target.txt");
    std::fs::write(&remote, b"old content").unwrap();

    let out = upload_blocking_with_outcome(
        &mgr,
        "sess-1",
        src.to_str().unwrap(),
        remote.to_str().unwrap(),
        &sink,
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("atomic upload ok");
    assert!(out.atomic, "regular file upload should complete atomically");
    assert_eq!(out.bytes_written, b"hello atomic upload".len() as u64);
    assert_eq!(std::fs::read(&remote).unwrap(), b"hello atomic upload");

    // 0 字节文件上传同样走原子语义且不留 .tmp。
    let empty_src = root.join("empty.txt");
    std::fs::write(&empty_src, b"").unwrap();
    let out0 = upload_blocking_with_outcome(
        &mgr,
        "sess-1",
        empty_src.to_str().unwrap(),
        remote.to_str().unwrap(),
        &sink,
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("zero-byte upload ok");
    assert!(out0.atomic);
    assert_eq!(out0.bytes_written, 0);
    assert_eq!(std::fs::read(&remote).unwrap(), b"");

    for entry in std::fs::read_dir(&root).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.contains(".catio.tmp."),
            "leftover remote .tmp file found: {name}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn upload_over_symlink_preserves_symlink_in_place() {
    use catio_lib::ssh::sftp::upload_blocking_with_outcome;
    let sink = noop_sink();

    let root = std::env::temp_dir().join(format!("catio-up-sym-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let real = root.join("real.txt");
    std::fs::write(&real, b"before").unwrap();
    let link = root.join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    let src = root.join("new.txt");
    std::fs::write(&src, b"after-symlink-write").unwrap();
    let out = upload_blocking_with_outcome(
        &mgr,
        "sess-1",
        src.to_str().unwrap(),
        link.to_str().unwrap(),
        &sink,
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("upload over symlink ok");
    assert!(
        !out.atomic,
        "symlink target should fall back to in-place write to avoid replacing symlink"
    );
    assert!(
        std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
        "symlink itself must be preserved"
    );
    assert_eq!(std::fs::read(&real).unwrap(), b"after-symlink-write");

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn sftp_write_file_strict_handles_mode_conflict_and_symlink() {
    use catio_lib::ssh::sftp::sftp_write_file_strict;
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!("catio-strict-w-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let addr = test_server::start_with_root(root.clone()).await;
    let mgr = manager_with_session(addr).await;

    // 1) 新建文件默认 0600 权限。
    let created = root.join("secret.env");
    let mtime1 = sftp_write_file_strict(
        &mgr,
        "sess-1",
        created.to_str().unwrap(),
        "TOKEN=abc\n",
        None,
        None,
        None,
    )
    .await
    .expect("create new file ok");
    assert!(mtime1 > 0);
    let mode1 = std::fs::metadata(&created).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode1, 0o600, "newly created file must default to 0600");

    // 2) 覆写已有文件继承其原权限（例如 0755），并支持乐观锁冲突检测。
    std::fs::set_permissions(&created, std::fs::Permissions::from_mode(0o755)).unwrap();
    let conflict = sftp_write_file_strict(
        &mgr,
        "sess-1",
        created.to_str().unwrap(),
        "SHOULD_NOT_WRITE",
        Some(12345), // 故意错误 mtime
        None,
        None,
    )
    .await;
    assert!(conflict.is_err(), "stale base_modified must be rejected");
    assert_eq!(std::fs::read(&created).unwrap(), b"TOKEN=abc\n");

    let _mtime2 = sftp_write_file_strict(
        &mgr,
        "sess-1",
        created.to_str().unwrap(),
        "TOKEN=updated\n",
        Some(mtime1),
        Some("TOKEN=abc\n".len() as u64),
        None,
    )
    .await
    .expect("matching optimistic lock should succeed");
    assert_eq!(std::fs::read(&created).unwrap(), b"TOKEN=updated\n");
    let mode2 = std::fs::metadata(&created).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode2, 0o755, "overwrite must preserve existing file mode 0755");

    // 3) 软链目标透过 canonicalize 更新真实文件，且保留软链本身。
    let link = root.join("secret-link.env");
    std::os::unix::fs::symlink(&created, &link).unwrap();
    let _mtime3 = sftp_write_file_strict(
        &mgr,
        "sess-1",
        link.to_str().unwrap(),
        "TOKEN=via-link\n",
        None,
        None,
        None,
    )
    .await
    .expect("write via symlink ok");
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read(&created).unwrap(), b"TOKEN=via-link\n");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn session_manager_snapshot_and_remove_hook_behavior() {
    use catio_lib::ssh::conn::connect_checked_with_health;
    use catio_lib::ssh::manager::{SessionHealth, SessionManager};

    let addr = test_server::start().await;
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let (handle, _fp, forwarded, jump, _trusted, disconnected) =
        connect_checked_with_health(&args, None)
            .await
            .expect("connect_checked_with_health");
    let mgr = SessionManager::default();
    let hooked_id = Arc::new(tokio::sync::Mutex::new(None::<String>));
    let hooked_clone = hooked_id.clone();
    mgr.set_remove_hook(Arc::new(move |sid| {
        let h = hooked_clone.clone();
        Box::pin(async move {
            *h.lock().await = Some(sid);
        })
    }));

    mgr.insert_with_health(
        "sess-health".into(),
        Session {
            handle,
            host: args.host.clone(),
            user: args.user.clone(),
            terms: HashMap::new(),
            forwarded,
            _jump: jump,
        },
        disconnected.clone(),
    )
    .await;

    let snap = mgr.session_snapshot("sess-health").expect("snapshot exists");
    assert_eq!(snap.user, test_server::TEST_USER);
    assert_eq!(snap.health, SessionHealth::Connected);

    // 模拟传输层断开标志置位，无锁快照立即可见 Disconnected。
    disconnected.store(true, Ordering::Release);
    let snap2 = mgr.session_snapshot("sess-health").expect("snapshot exists");
    assert_eq!(snap2.health, SessionHealth::Disconnected);

    let removed = mgr.remove("sess-health").await;
    assert!(removed.is_some());
    assert!(mgr.session_snapshot("sess-health").is_none());
    assert_eq!(
        hooked_id.lock().await.as_deref(),
        Some("sess-health"),
        "remove_hook must fire with removed session id"
    );
}
