mod common;
use common::test_server;

use catio_lib::ssh::conn::{
    connect_authenticated, connect_checked, test_connection, AuthMethod, ConnectArgs,
};

#[tokio::test]
async fn test_server_starts_and_binds() {
    let addr = test_server::start().await;
    assert_eq!(addr.ip().to_string(), "127.0.0.1");
    assert!(addr.port() > 0);
}

#[tokio::test]
async fn connects_with_password() {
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
    let (handle, fp, _, _) = connect_authenticated(&args).await.expect("should connect");
    assert!(!fp.is_empty(), "fingerprint captured");
    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();
}

#[tokio::test]
async fn rejects_wrong_password() {
    let addr = test_server::start().await;
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some("wrong".into()),
        second_factor: None,
        jump: None,
    };
    assert!(connect_authenticated(&args).await.is_err());
}

#[tokio::test]
async fn rejects_host_key_mismatch() {
    let dir = std::env::temp_dir().join(format!("catio-kh-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let addr = test_server::start().await;
    let hp = format!("{}:{}", addr.ip(), addr.port());
    std::fs::write(dir.join("known_hosts"), format!("{hp} SHA256:bogus\n")).unwrap();
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let res = connect_checked(&args, Some(dir.as_path())).await;
    assert!(matches!(res, Err(catio_lib::ssh::SshError::HostKeyMismatch)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn trusts_known_host() {
    // Step 1: connect with no known_hosts to learn the real fingerprint.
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
    let (handle, fp, _, _, _) = connect_checked(&args, None).await.expect("first connect");
    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();

    // Step 2: pre-write the real fingerprint and verify it is trusted.
    let hp = format!("{}:{}", addr.ip(), addr.port());
    let dir = std::env::temp_dir().join(format!("catio-kh-trust-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("known_hosts"), format!("{hp} {fp}\n")).unwrap();

    let (handle2, fp2, _, _, trusted) = connect_checked(&args, Some(dir.as_path()))
        .await
        .expect("second connect should succeed");
    assert!(trusted, "host should be trusted");
    assert_eq!(fp, fp2, "fingerprint should be stable");
    handle2
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_connection_ok_with_correct_password() {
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
    let res = test_connection(args).await;
    assert!(res.ok, "test should succeed with correct password");
    assert!(res.error.is_none(), "no error on success");
    // latency_ms is always set (>=0); just confirm the field is present and sane.
    assert!(res.latency_ms < 60_000, "latency should be a sane value");
}

#[tokio::test]
async fn test_connection_fails_with_wrong_password() {
    let addr = test_server::start().await;
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some("wrong".into()),
        second_factor: None,
        jump: None,
    };
    let res = test_connection(args).await;
    assert!(!res.ok, "test should fail with wrong password");
    assert!(res.error.is_some(), "error should be set on failure");
}

// ESXi(dropbear) 只接受 keyboard-interactive、拒绝 password。客户端必须像
// OpenSSH 一样从 password 回退到 keyboard-interactive，才能用密码连上。
#[tokio::test]
async fn password_auth_falls_back_to_keyboard_interactive() {
    let addr = test_server::start_keyboard_interactive().await;
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let res = test_connection(args).await;
    assert!(res.ok, "应回退到 keyboard-interactive 并成功: {:?}", res.error);
}

// keyboard-interactive 回退在密码错误时仍应判定为认证失败(不误判为成功)。
#[tokio::test]
async fn keyboard_interactive_rejects_wrong_password() {
    let addr = test_server::start_keyboard_interactive().await;
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some("wrong".into()),
        second_factor: None,
        jump: None,
    };
    let res = test_connection(args).await;
    assert!(!res.ok, "错误密码不应通过 keyboard-interactive");
}

// 性能根因回归：服务器只广播 keyboard-interactive(复现 ESXi)时，客户端应靠 none
// 探测直接走 keyboard-interactive、**绝不尝试 password**——盲试 password 会触发服务端
// 的失败惩罚延迟(实测十余秒)，正是它把连接/测试连接拖慢的。
#[tokio::test]
async fn keyboard_interactive_skips_password_probe() {
    let (addr, password_attempted) = test_server::start_keyboard_interactive_observed().await;
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let res = test_connection(args).await;
    assert!(res.ok, "应经 keyboard-interactive 连接成功: {:?}", res.error);
    assert!(
        !password_attempted.load(std::sync::atomic::Ordering::SeqCst),
        "none 探测应跳过 password，但服务端收到了 password 尝试（会触发失败延迟）"
    );
}

#[tokio::test]
async fn connects_with_key_file() {
    let addr = test_server::start().await;
    let key_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/id_test");
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::KeyFile {
            path: key_path.into(),
        },
        secret: None,
        second_factor: None,
        jump: None,
    };
    let (handle, _fp, _, _) = connect_authenticated(&args).await.expect("key auth");
    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();
}

#[tokio::test]
async fn connects_with_encrypted_key_file_and_reports_passphrase_required() {
    use russh::keys::{Algorithm, PrivateKey};

    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("id_enc");
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let pem = key
        .encrypt(&mut rand::rng(), "secret-pass")
        .unwrap()
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap();
    std::fs::write(&key_path, pem.as_bytes()).unwrap();

    let addr = test_server::start().await;

    // 缺口令 → 返回结构化 PassphraseRequired（而非笼统 IO 错误）
    let missing_args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::KeyFile {
            path: key_path.to_string_lossy().into(),
        },
        secret: None,
        second_factor: None,
        jump: None,
    };
    let err = connect_authenticated(&missing_args)
        .await
        .err()
        .expect("should require passphrase");
    assert!(matches!(err, catio_lib::ssh::SshError::PassphraseRequired));

    let test_res = test_connection(missing_args).await;
    assert!(!test_res.ok);
    assert_eq!(test_res.error_kind.as_deref(), Some("PassphraseRequired"));

    // 错口令 → AuthFailed
    let wrong_args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::KeyFile {
            path: key_path.to_string_lossy().into(),
        },
        secret: Some("wrong-pass".into()),
        second_factor: None,
        jump: None,
    };
    let err = connect_authenticated(&wrong_args)
        .await
        .err()
        .expect("wrong passphrase should fail");
    assert!(matches!(err, catio_lib::ssh::SshError::AuthFailed));

    // 正确口令（带引号路径同样支持）→ 成功连接
    let ok_args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::KeyFile {
            path: format!("\"{}\"", key_path.display()),
        },
        secret: Some("secret-pass".into()),
        second_factor: None,
        jump: None,
    };
    let (handle, _fp, _, _) = connect_authenticated(&ok_args)
        .await
        .expect("encrypted key auth should succeed");
    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();
}

#[tokio::test]
async fn connects_with_rsa_key_file_using_sha2() {
    use russh::keys::{Algorithm, PrivateKey};

    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("id_rsa");
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Rsa { hash: None }).unwrap();
    let pem = key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap();
    std::fs::write(&key_path, pem.as_bytes()).unwrap();

    let addr = test_server::start().await;
    let args = ConnectArgs {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::KeyFile {
            path: key_path.to_string_lossy().into(),
        },
        secret: None,
        second_factor: None,
        jump: None,
    };
    let (handle, _fp, _, _) = connect_authenticated(&args)
        .await
        .expect("RSA key auth should negotiate SHA-2 and succeed");
    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();
}

/// 可选真实 OpenSSH 验证（由环境变量门控，默认跳过）：
///   * `CATIO_TEST_OPENSSH_PORT` / `CATIO_TEST_OPENSSH_USER` / `CATIO_TEST_OPENSSH_KEY`
///   * `CATIO_TEST_OPENSSH_EXPECT=ok`（纯公钥，含 rsa-sha2-only）或 `mfa`（`AuthenticationMethods publickey,password`）
#[tokio::test]
async fn connects_to_real_openssh_when_env_set() {
    let Ok(port_str) = std::env::var("CATIO_TEST_OPENSSH_PORT") else {
        return;
    };
    let port: u16 = port_str.parse().expect("valid CATIO_TEST_OPENSSH_PORT");
    let user = std::env::var("CATIO_TEST_OPENSSH_USER").expect("CATIO_TEST_OPENSSH_USER");
    let key_path = std::env::var("CATIO_TEST_OPENSSH_KEY").expect("CATIO_TEST_OPENSSH_KEY");
    let expect = std::env::var("CATIO_TEST_OPENSSH_EXPECT").unwrap_or_else(|_| "ok".into());

    let args = ConnectArgs {
        host: "127.0.0.1".into(),
        port,
        user,
        auth: AuthMethod::KeyFile { path: key_path },
        secret: std::env::var("CATIO_TEST_OPENSSH_SECRET").ok(),
        second_factor: std::env::var("CATIO_TEST_OPENSSH_SECOND_FACTOR").ok(),
        jump: None,
    };

    match expect.as_str() {
        "ok" => {
            let (handle, fp, _, _) = connect_authenticated(&args)
                .await
                .expect("real OpenSSH key auth should succeed");
            assert!(fp.starts_with("SHA256:"));
            handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await
                .ok();
        }
        "mfa_prompt" => {
            let err = connect_authenticated(&args)
                .await
                .err()
                .expect("MFA server without password should require additional auth");
            assert!(
                matches!(err, catio_lib::ssh::SshError::AdditionalAuthRequired),
                "expected AdditionalAuthRequired, got: {err:?}"
            );
        }
        "mfa_auth_failed" => {
            let err = connect_authenticated(&args)
                .await
                .err()
                .expect("MFA server with wrong password should fail auth");
            assert!(
                matches!(err, catio_lib::ssh::SshError::AuthFailed),
                "expected AuthFailed, got: {err:?}"
            );
        }
        other => panic!("unexpected CATIO_TEST_OPENSSH_EXPECT={other}"),
    }
}

#[tokio::test]
async fn jump_host_known_hosts_mismatch_is_rejected() {
    let target = test_server::start().await;
    let jump = test_server::start_forwarding().await;
    let dir = tempfile::tempdir().unwrap();
    let jump_hp = format!("{}:{}", jump.ip(), jump.port());
    // Seed a bogus fingerprint for the jump host; target must not even be reached.
    std::fs::write(
        dir.path().join("known_hosts"),
        format!("{jump_hp} SHA256:bogus-jump-fp\n"),
    )
    .unwrap();

    let args = ConnectArgs {
        host: target.ip().to_string(),
        port: target.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: Some(catio_lib::ssh::conn::JumpSpec {
            host: jump.ip().to_string(),
            port: jump.port(),
            user: test_server::TEST_USER.into(),
            auth: AuthMethod::Password,
            secret: Some(test_server::TEST_PW.into()),
            second_factor: None,
        }),
    };
    let res = connect_checked(&args, Some(dir.path())).await;
    assert!(
        matches!(res, Err(catio_lib::ssh::SshError::HostKeyMismatch)),
        "mismatched jump host key must fail with HostKeyMismatch"
    );
}

#[tokio::test]
async fn jump_host_unknown_marks_connection_untrusted_even_when_target_is_known() {
    let target = test_server::start().await;
    let jump = test_server::start_forwarding().await;
    let dir = tempfile::tempdir().unwrap();

    // Learn target fingerprint and trust ONLY target (NOT jump)
    let target_only = ConnectArgs {
        host: target.ip().to_string(),
        port: target.port(),
        user: test_server::TEST_USER.into(),
        auth: AuthMethod::Password,
        secret: Some(test_server::TEST_PW.into()),
        second_factor: None,
        jump: None,
    };
    let (h, target_fp, _, _, _) = connect_checked(&target_only, None).await.unwrap();
    let _ = h.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    std::fs::write(
        dir.path().join("known_hosts"),
        format!("{}:{} {target_fp}\n", target.ip(), target.port()),
    )
    .unwrap();

    let args = ConnectArgs {
        jump: Some(catio_lib::ssh::conn::JumpSpec {
            host: jump.ip().to_string(),
            port: jump.port(),
            user: test_server::TEST_USER.into(),
            auth: AuthMethod::Password,
            secret: Some(test_server::TEST_PW.into()),
            second_factor: None,
        }),
        ..target_only
    };
    let (handle, _fp, _, jump_h, trusted) = connect_checked(&args, Some(dir.path()))
        .await
        .expect("unknown jump host should connect with trusted=false");
    assert!(!trusted, "unknown jump host must yield trusted=false");
    let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    if let Some(jh) = jump_h {
        let _ = jh.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    }
}
