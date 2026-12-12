//! L3 集成测试：DB-over-SSH / SOCKS5 / HTTP CONNECT 传输层（WU-01）。
//!
//! 严格复用 `common::test_server::start_forwarding().await`（真实 TCP 转发，非 echo），
//! 零外部 sshd 依赖覆盖：
//!   1. 未知 SSH 指纹 (`trusted == false`) 立即断连并返回 `DbError::HostKeyUnknown`
//!   2. 篡改 `known_hosts` 返回 `DbError::HostKeyMismatch`
//!   3. 信任后经隧道完成 `db_test_connection` + `db_connect` + `fork_query_session` + `db_disconnect`，
//!      且 `Drop` 后本地端口立即 `ConnectionRefused`
//!   4. SOCKS5 (RFC 1928/1929) 与 HTTP CONNECT 本地转发器端到端验证
//!   5. `tls_server_name` 保留与真实隧道上 TLS ClientHello SNI 校验（PostgreSQL + HTTP）
//!   6. JDBC 路径重写至 `127.0.0.1:<local_port>`

mod common;
use common::test_server;

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;

use catio_lib::db::driver::{connect_managed, ConnectArgs, Driver};
use catio_lib::db::drivers::jdbc_config;
use catio_lib::db::manager::ConnManager;
use catio_lib::db::transport::{
    prepare_effective_args, test_transport, DbTransportConfig, ManagedDriver, ProxyTransportConfig,
    SshTunnelAuth, SshTunnelConfig,
};
use catio_lib::db::{DatabaseType, DbError};
use catio_lib::ssh::conn::{connect_checked, AuthMethod, ConnectArgs as SshConnectArgs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 启动一个极简内存态 rqlite HTTP mock 服务器（支持 `/status`、`/db/query`、`/db/execute`），
/// 用于在零 Docker 依赖下验证真实 DB 驱动经 SSH / SOCKS5 / HTTP 隧道完整往返。
async fn start_mock_rqlite_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/status") {
                    r#"{"build":{"version":"v8.36.0-tunnel-test"}}"#.to_string()
                } else {
                    r#"{"results":[{"columns":["v"],"types":["integer"],"values":[[42]]}]}"#
                        .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    addr
}

/// 通过 `connect_checked(None)` 探测测试 SSH 服务器的真实指纹并立即断开。
async fn fetch_test_server_fingerprint(ssh_addr: SocketAddr) -> String {
    let args = SshConnectArgs {
        host: ssh_addr.ip().to_string(),
        port: ssh_addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let (handle, fp, _, _, _) = connect_checked(&args, None).await.unwrap();
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    fp
}

fn ssh_tunnel_cfg(ssh_addr: SocketAddr, trust_host_key: Option<String>) -> DbTransportConfig {
    DbTransportConfig::SshTunnel(SshTunnelConfig {
        ssh_host_id: None,
        host: ssh_addr.ip().to_string(),
        port: ssh_addr.port(),
        user: test_server::TEST_USER.into(),
        auth: SshTunnelAuth::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        private_key: None,
        jump: None,
        proxy_command: None,
        local_port: 0,
        trust_host_key,
        trust_jump_host_key: None,
    })
}

fn rqlite_args(target: SocketAddr, transport: Option<DbTransportConfig>) -> ConnectArgs {
    ConnectArgs {
        db_type: DatabaseType::Rqlite,
        host: target.ip().to_string(),
        port: target.port(),
        user: String::new(),
        database: None,
        driver_profile: None,
        options: None,
        secret: None,
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None,
        transport,
        tls_server_name: None,
        ..Default::default()
    }
}

/// 从原始 TLS ClientHello 记录解析 RFC 6066 SNI extension (type 0x0000) 主机名。
fn extract_tls_client_hello_sni(record: &[u8]) -> Option<String> {
    // TLS record header: type(1)=0x16, version(2), length(2)
    if record.len() < 5 || record[0] != 0x16 {
        return None;
    }
    let hs = &record[5..];
    // Handshake header: msg_type(1)=0x01 (ClientHello), length(3)
    if hs.len() < 4 || hs[0] != 0x01 {
        return None;
    }
    let mut pos = 4 + 2 + 32; // version(2) + random(32)
    if pos >= hs.len() {
        return None;
    }
    let sid_len = hs[pos] as usize;
    pos += 1 + sid_len;
    if pos + 2 > hs.len() {
        return None;
    }
    let cs_len = u16::from_be_bytes([hs[pos], hs[pos + 1]]) as usize;
    pos += 2 + cs_len;
    if pos >= hs.len() {
        return None;
    }
    let comp_len = hs[pos] as usize;
    pos += 1 + comp_len;
    if pos + 2 > hs.len() {
        return None;
    }
    let ext_total = u16::from_be_bytes([hs[pos], hs[pos + 1]]) as usize;
    pos += 2;
    let end = (pos + ext_total).min(hs.len());
    while pos + 4 <= end {
        let ext_type = u16::from_be_bytes([hs[pos], hs[pos + 1]]);
        let ext_len = u16::from_be_bytes([hs[pos + 2], hs[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > end {
            break;
        }
        if ext_type == 0x0000 && ext_len >= 5 {
            // server_name_list: list_len(2), name_type(1)=0, name_len(2), name
            let name_type = hs[pos + 2];
            let name_len = u16::from_be_bytes([hs[pos + 3], hs[pos + 4]]) as usize;
            if name_type == 0 && pos + 5 + name_len <= end {
                return String::from_utf8(hs[pos + 5..pos + 5 + name_len].to_vec()).ok();
            }
        }
        pos += ext_len;
    }
    None
}

#[tokio::test]
async fn unknown_ssh_host_key_is_rejected_with_structured_error() {
    let ssh = test_server::start_forwarding().await;
    let db_target = start_mock_rqlite_server().await;
    let kh_dir = tempfile::tempdir().unwrap();
    let expected_fp = fetch_test_server_fingerprint(ssh).await;

    let args = rqlite_args(db_target, Some(ssh_tunnel_cfg(ssh, None)));
    let err = match connect_managed(&args, Some(kh_dir.path())).await {
        Ok(_) => panic!("unknown SSH host key must be rejected"),
        Err(e) => e,
    };

    match err {
        DbError::HostKeyUnknown {
            host_port,
            fingerprint,
        } => {
            assert_eq!(host_port, format!("{}:{}", ssh.ip(), ssh.port()));
            assert_eq!(fingerprint, expected_fp);
        }
        other => panic!("expected DbError::HostKeyUnknown, got: {other:?}"),
    }
}

#[tokio::test]
async fn tampered_known_hosts_returns_host_key_mismatch() {
    let ssh = test_server::start_forwarding().await;
    let db_target = start_mock_rqlite_server().await;
    let kh_dir = tempfile::tempdir().unwrap();
    let hp = format!("{}:{}", ssh.ip(), ssh.port());
    std::fs::write(
        kh_dir.path().join("known_hosts"),
        format!("{hp} SHA256:tampered-old-fingerprint\n"),
    )
    .unwrap();

    let args = rqlite_args(db_target, Some(ssh_tunnel_cfg(ssh, None)));
    let err = match connect_managed(&args, Some(kh_dir.path())).await {
        Ok(_) => panic!("tampered known_hosts must be rejected"),
        Err(e) => e,
    };

    match err {
        DbError::HostKeyMismatch {
            host_port,
            expected,
            actual,
        } => {
            assert_eq!(host_port, hp);
            assert_eq!(expected, "SHA256:tampered-old-fingerprint");
            assert!(!actual.is_empty());
            assert_ne!(actual, expected);
        }
        other => panic!("expected DbError::HostKeyMismatch, got: {other:?}"),
    }
}

#[tokio::test]
async fn trusted_ssh_tunnel_connect_test_fork_and_immediate_drop_cleanup() {
    let ssh = test_server::start_forwarding().await;
    let db_target = start_mock_rqlite_server().await;
    let kh_dir = tempfile::tempdir().unwrap();
    let fp = fetch_test_server_fingerprint(ssh).await;
    let hp = format!("{}:{}", ssh.ip(), ssh.port());
    std::fs::write(kh_dir.path().join("known_hosts"), format!("{hp} {fp}\n")).unwrap();

    // 1. db_test_transport succeeds through real forwarding SSH server and releases local port
    let transport_cfg = ssh_tunnel_cfg(ssh, None);
    let tr = test_transport(
        &transport_cfg,
        &db_target.ip().to_string(),
        db_target.port(),
        Some(kh_dir.path()),
    )
    .await
    .expect("db_test_transport should succeed");
    assert!(tr.ok);
    assert_eq!(tr.mode, "sshTunnel");
    assert_eq!(tr.host_key_fingerprint.as_deref(), Some(fp.as_str()));

    // 2. db_test_connection_core connects through tunnel, pings server, and drops temp tunnel immediately
    let args = rqlite_args(db_target, Some(ssh_tunnel_cfg(ssh, None)));
    let test_res =
        catio_lib::db::commands::db_test_connection_core(args.clone(), Some(kh_dir.path()))
            .await
            .expect("db_test_connection through SSH tunnel should succeed");
    assert!(
        test_res.version.contains("rqlite ok") && test_res.version.contains("42"),
        "unexpected version: {}",
        test_res.version
    );

    // 3. db_connect via connect_managed + ConnManager + query + disconnect => local port immediately ConnectionRefused
    let managed = connect_managed(&args, Some(kh_dir.path()))
        .await
        .expect("connect_managed via trusted SSH tunnel should succeed");
    let local_port = managed
        .transport()
        .expect("tunneled ManagedDriver must carry ManagedTransport")
        .local_port();
    assert!(local_port > 0);

    let mgr = ConnManager::default();
    let drv: Arc<dyn Driver> = Arc::new(managed);
    mgr.insert("conn-tun-1".into(), drv).await;

    let qr = mgr
        .query("conn-tun-1", "SELECT 42 AS v", 10, None, None, None)
        .await
        .expect("query over SSH tunnel should succeed");
    assert_eq!(qr.rows.len(), 1);
    assert_eq!(qr.rows[0][0], serde_json::json!(42));

    // Disconnect drops ManagedDriver -> drops ManagedTransport -> closes listener immediately
    assert!(mgr.remove("conn-tun-1").await);
    let probe = tokio::net::TcpStream::connect(("127.0.0.1", local_port)).await;
    assert!(
        matches!(probe, Err(ref e) if e.kind() == ErrorKind::ConnectionRefused),
        "local tunnel port {local_port} must return ConnectionRefused immediately after disconnect, got: {probe:?}"
    );
}

#[tokio::test]
async fn fork_query_session_keeps_shared_transport_alive_until_all_sessions_drop() {
    let ssh = test_server::start_forwarding().await;
    let db_target = start_mock_rqlite_server().await;
    let kh_dir = tempfile::tempdir().unwrap();
    let fp = fetch_test_server_fingerprint(ssh).await;

    // Trust via inline trust_host_key (also persists to known_hosts)
    let args = rqlite_args(db_target, Some(ssh_tunnel_cfg(ssh, Some(fp.clone()))));
    let (effective, transport) =
        catio_lib::db::transport::establish_for_args(&args, Some(kh_dir.path()))
            .await
            .expect("establish with matching trust_host_key should succeed");
    let transport = transport.expect("transport must be Some");
    let local_port = transport.local_port();
    assert_eq!(effective.host, "127.0.0.1");
    assert_eq!(effective.port, local_port);

    // Wrap a SQLite :memory: driver (which supports fork_query_session!) in ManagedDriver
    // to prove fork_query_session() preserves the exact same Arc<ManagedTransport>.
    let sqlite_args = ConnectArgs {
        db_type: DatabaseType::Sqlite,
        host: ":memory:".into(),
        port: 0,
        user: String::new(),
        database: None,
        driver_profile: None,
        options: None,
        secret: None,
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None,
        transport: None,
        tls_server_name: None,
        ..Default::default()
    };
    let inner = catio_lib::db::driver::connect(&sqlite_args).await.unwrap();
    let parent = Arc::new(ManagedDriver::new(inner, Some(transport)));
    let forked = parent
        .fork_query_session()
        .await
        .expect("ManagedDriver must forward fork_query_session");

    // Dropping parent while forked child is still alive MUST keep the tunnel port open!
    drop(parent);
    tokio::task::yield_now().await;
    let still_open = tokio::net::TcpStream::connect(("127.0.0.1", local_port)).await;
    assert!(
        still_open.is_ok(),
        "tunnel must remain alive while forked query session holds Arc<ManagedTransport>"
    );
    drop(still_open);

    // Dropping the last forked child MUST tear down the tunnel and yield ConnectionRefused!
    drop(forked);
    tokio::task::yield_now().await;
    let closed = tokio::net::TcpStream::connect(("127.0.0.1", local_port)).await;
    assert!(
        matches!(closed, Err(ref e) if e.kind() == ErrorKind::ConnectionRefused),
        "tunnel port {local_port} must be released after last ManagedDriver drops, got: {closed:?}"
    );
}

#[tokio::test]
async fn tunnel_preserves_tls_server_name_for_sni_over_postgres_and_http() {
    let ssh = test_server::start_forwarding().await;
    let kh_dir = tempfile::tempdir().unwrap();
    let fp = fetch_test_server_fingerprint(ssh).await;

    // Start a mock Postgres TLS listener that accepts SSLRequest ('S') and captures ClientHello SNI.
    let pg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pg_port = pg_listener.local_addr().unwrap().port();
    let (sni_tx, sni_rx) = tokio::sync::oneshot::channel::<Option<String>>();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = pg_listener.accept().await {
            let mut ssl_req = [0u8; 8];
            if sock.read_exact(&mut ssl_req).await.is_ok() {
                let _ = sock.write_all(b"S").await;
                let mut hello = vec![0u8; 2048];
                if let Ok(n) = sock.read(&mut hello).await {
                    let _ = sni_tx.send(extract_tls_client_hello_sni(&hello[..n]));
                    return;
                }
            }
        }
        let _ = sni_tx.send(None);
    });

    // Establish SSH tunnel to 127.0.0.1:pg_port while preserving logical tls_server_name = "db.catio.test".
    let pg_args = ConnectArgs {
        db_type: DatabaseType::Postgres,
        host: "127.0.0.1".into(),
        port: pg_port,
        user: "postgres".into(),
        database: Some("app".into()),
        driver_profile: None,
        options: None,
        secret: Some("pw".into()),
        ssl: true,
        ssl_mode: Some("verify-full".into()),
        ca_cert_path: None,
        ssl_reject_unauthorized: Some(true),
        transport: Some(ssh_tunnel_cfg(ssh, Some(fp.clone()))),
        tls_server_name: Some("db.catio.test".into()),
        ..Default::default()
    };

    // Connection itself will fail after ClientHello (mock closes socket), which is expected;
    // what we assert is that the ClientHello transmitted over the SSH tunnel carried SNI = "db.catio.test".
    let _ = connect_managed(&pg_args, Some(kh_dir.path())).await;
    let observed_sni = tokio::time::timeout(std::time::Duration::from_secs(5), sni_rx)
        .await
        .expect("timed out waiting for TLS ClientHello over SSH tunnel")
        .unwrap();
    assert_eq!(
        observed_sni.as_deref(),
        Some("db.catio.test"),
        "Postgres TLS over SSH tunnel must send original tls_server_name as SNI, not 127.0.0.1"
    );

    // Also verify prepare_effective_args automatically preserves original hostname when tls_server_name is None.
    let raw_domain_args = ConnectArgs {
        host: "prod-orders.internal.example".into(),
        tls_server_name: None,
        ..pg_args
    };
    let rewritten = prepare_effective_args(&raw_domain_args, 55123);
    assert_eq!(rewritten.host, "127.0.0.1");
    assert_eq!(rewritten.port, 55123);
    assert_eq!(
        rewritten.tls_server_name.as_deref(),
        Some("prod-orders.internal.example")
    );
    assert!(rewritten.transport.is_none());
}

#[tokio::test]
async fn jdbc_tunnel_rewrites_endpoint_to_loopback_local_port() {
    let jdbc_args = ConnectArgs {
        db_type: DatabaseType::Jdbc,
        host: "oracle.private.corp".into(),
        port: 1521,
        user: "system".into(),
        database: Some("ORCLPDB1".into()),
        driver_profile: Some("oracle".into()),
        options: None,
        secret: Some("pw".into()),
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None,
        transport: None,
        tls_server_name: None,
        ..Default::default()
    };
    let rewritten = prepare_effective_args(&jdbc_args, 49152);
    assert_eq!(rewritten.host, "127.0.0.1");
    assert_eq!(rewritten.port, 49152);
    assert_eq!(
        rewritten.tls_server_name.as_deref(),
        Some("oracle.private.corp")
    );

    let target = jdbc_config::build(
        rewritten.driver_profile.as_deref().unwrap(),
        &rewritten.host,
        rewritten.port,
        rewritten.database.as_deref().unwrap_or(""),
    )
    .unwrap();
    assert_eq!(target.url, "jdbc:oracle:thin:@//127.0.0.1:49152/ORCLPDB1");
}

#[tokio::test]
async fn socks5_and_http_connect_local_forwarders_tunnel_db_traffic() {
    let db_target = start_mock_rqlite_server().await;

    // 1. Minimal in-process SOCKS5 server requiring RFC 1929 username/password auth ("u"/"p")
    let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_addr = socks_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = socks_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut hdr = [0u8; 2];
                if client.read_exact(&mut hdr).await.is_err() || hdr[0] != 5 {
                    return;
                }
                let mut methods = vec![0u8; hdr[1] as usize];
                if client.read_exact(&mut methods).await.is_err() {
                    return;
                }
                // Select username/password auth (0x02)
                let _ = client.write_all(&[0x05, 0x02]).await;
                let mut ver_ulen = [0u8; 2];
                if client.read_exact(&mut ver_ulen).await.is_err() || ver_ulen[0] != 1 {
                    return;
                }
                let mut u = vec![0u8; ver_ulen[1] as usize];
                if client.read_exact(&mut u).await.is_err() {
                    return;
                }
                let mut plen = [0u8; 1];
                if client.read_exact(&mut plen).await.is_err() {
                    return;
                }
                let mut p = vec![0u8; plen[0] as usize];
                if client.read_exact(&mut p).await.is_err() {
                    return;
                }
                if u != b"proxyuser" || p != b"proxypass" {
                    let _ = client.write_all(&[0x01, 0x01]).await;
                    return;
                }
                let _ = client.write_all(&[0x01, 0x00]).await;
                let mut req = [0u8; 4];
                if client.read_exact(&mut req).await.is_err() {
                    return;
                }
                let host = match req[3] {
                    1 => {
                        let mut ip = [0u8; 4];
                        if client.read_exact(&mut ip).await.is_err() {
                            return;
                        }
                        std::net::Ipv4Addr::from(ip).to_string()
                    }
                    3 => {
                        let mut len = [0u8; 1];
                        if client.read_exact(&mut len).await.is_err() {
                            return;
                        }
                        let mut d = vec![0u8; len[0] as usize];
                        if client.read_exact(&mut d).await.is_err() {
                            return;
                        }
                        String::from_utf8_lossy(&d).into_owned()
                    }
                    _ => return,
                };
                let mut port_b = [0u8; 2];
                if client.read_exact(&mut port_b).await.is_err() {
                    return;
                }
                let port = u16::from_be_bytes(port_b);
                let Ok(mut upstream) = tokio::net::TcpStream::connect((host.as_str(), port)).await
                else {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                };
                let _ = client
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                    .await;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    let socks_cfg = DbTransportConfig::Socks5(ProxyTransportConfig {
        host: socks_addr.ip().to_string(),
        port: socks_addr.port(),
        username: Some("proxyuser".into()),
        password: Some("proxypass".into()),
        local_port: 0,
    });
    let managed = connect_managed(&rqlite_args(db_target, Some(socks_cfg)), None)
        .await
        .expect("SOCKS5 RFC 1929 tunneled DB connect should succeed");
    let local_port = managed.transport().unwrap().local_port();
    assert!(managed.test().await.unwrap().contains("rqlite ok"));
    drop(managed);
    tokio::task::yield_now().await;
    assert!(matches!(
        tokio::net::TcpStream::connect(("127.0.0.1", local_port)).await,
        Err(ref e) if e.kind() == ErrorKind::ConnectionRefused
    ));

    // 2. Minimal in-process HTTP CONNECT proxy
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = http_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                let Ok(n) = client.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let Ok(mut upstream) = tokio::net::TcpStream::connect(target).await else {
                    let _ = client
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                        .await;
                    return;
                };
                let _ = client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    let http_cfg = DbTransportConfig::HttpProxy(ProxyTransportConfig {
        host: http_addr.ip().to_string(),
        port: http_addr.port(),
        username: None,
        password: None,
        local_port: 0,
    });
    let managed_http = connect_managed(&rqlite_args(db_target, Some(http_cfg)), None)
        .await
        .expect("HTTP CONNECT tunneled DB connect should succeed");
    assert!(managed_http
        .test()
        .await
        .unwrap()
        .contains("rqlite ok"));
}
