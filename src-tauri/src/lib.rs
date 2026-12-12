pub mod agent;
pub mod auth;
pub mod automation;
pub mod db;
pub mod diagnostics;
pub mod events;
pub mod localterm;
pub mod mcp;
pub mod netmatch;
pub mod rdp;
pub mod scan;
pub mod secrets;
pub mod server;
pub mod server_mcp;
pub mod server_ws;
pub mod ssh;
mod server_sql_file;
pub mod vnc;
pub mod vncconn;
pub mod runtime_diagnostics;
pub mod optical;
pub mod installation;

use db::manager::ConnManager;
use ssh::manager::SessionManager;

#[cfg(desktop)]
const TRAY_SHOW_WINDOW_ID: &str = "show-window";
#[cfg(desktop)]
const TRAY_QUIT_ID: &str = "quit";
#[cfg(desktop)]
const TRAY_LOGS_ID: &str = "diagnostic-logs";
#[cfg(desktop)]
const TRAY_RELOAD_ID: &str = "reload-window";
#[cfg(desktop)]
const MAIN_WINDOW_LABEL: &str = "main";

#[cfg(desktop)]
fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    use tauri::Manager;

    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        runtime_diagnostics::record("window-restore-request", serde_json::json!({
            "visible": window.is_visible().ok(), "minimized": window.is_minimized().ok()
        }));
        runtime_diagnostics::record_result("window-show", &window.show());
        runtime_diagnostics::record_result("window-unminimize", &window.unminimize());
        runtime_diagnostics::record_result("window-focus", &window.set_focus());
        runtime_diagnostics::record("window-restore-complete", serde_json::json!({
            "visible": window.is_visible().ok(), "minimized": window.is_minimized().ok(),
            "position": window.outer_position().ok().map(|p| (p.x, p.y)),
            "size": window.outer_size().ok().map(|s| (s.width, s.height))
        }));
    } else {
        runtime_diagnostics::record("window-missing", serde_json::json!({}));
    }
}

#[cfg(desktop)]
fn setup_system_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::{
        menu::{Menu, MenuItem},
        tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    };

    let show_window = MenuItem::with_id(app, TRAY_SHOW_WINDOW_ID, "显示窗口", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, TRAY_QUIT_ID, "退出", true, None::<&str>)?;
    let logs = MenuItem::with_id(app, TRAY_LOGS_ID, "打开诊断日志 / Diagnostic logs", true, None::<&str>)?;
    let reload = MenuItem::with_id(app, TRAY_RELOAD_ID, "重新加载界面 / Reload UI", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_window, &reload, &logs, &quit])?;

    let mut tray = TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .tooltip("Catio")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            TRAY_SHOW_WINDOW_ID => show_main_window(app),
            TRAY_LOGS_ID => {
                let result = runtime_diagnostics::diagnostics_open_dir(app.clone());
                runtime_diagnostics::record_result("open-diagnostic-directory", &result);
            }
            TRAY_RELOAD_ID => {
                use tauri::Manager;
                show_main_window(app);
                if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
                    runtime_diagnostics::record_result("window-reload", &window.reload());
                }
            }
            TRAY_QUIT_ID => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(event, TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. }) {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        tray = tray.icon(icon);
    }

    tray.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    runtime_diagnostics::init(&context.config().identifier);
    match tauri::webview_version() {
        Ok(version) => runtime_diagnostics::record("webview-runtime", serde_json::json!({"version": version})),
        Err(error) => runtime_diagnostics::record_result("webview-runtime", &Err::<(), _>(error)),
    }
    // WebKitGTK's DMABUF renderer can produce a blank WebView on some Linux
    // setups, notably NVIDIA proprietary drivers and virtual displays.
    #[cfg(target_os = "linux")]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    let local_workspaces = std::sync::Arc::new(agent::local_files::LocalWorkspaces::default());
    let ssh_sessions = std::sync::Arc::new(SessionManager::default());
    let mcp_jobs = std::sync::Arc::new(ssh::jobs::McpJobManager::default());
    {
        let jobs_for_hook = mcp_jobs.clone();
        ssh_sessions.set_remove_hook(std::sync::Arc::new(move |sid| {
            let j = jobs_for_hook.clone();
            Box::pin(async move {
                j.on_session_removed(&sid).await;
            })
        }));
    }
    let app = tauri::Builder::default()
        .append_invoke_initialization_script(include_str!("diagnostics-bootstrap.js"))
        .on_page_load(|_webview, payload| {
            // Do not record URLs: navigation can contain credentials/query data.
            runtime_diagnostics::record("page-load", serde_json::json!({"phase": format!("{:?}", payload.event())}));
        })
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(ssh_sessions.clone())
        .manage(mcp_jobs)
        .manage(ConnManager::default())
        .manage(std::sync::Arc::new(agent::AgentRuntime::production().with_local_workspaces(local_workspaces.clone()).with_background_ssh(ssh_sessions)))
        .manage(local_workspaces)
        .manage(mcp::McpState::default())
        .manage(scan::ScanState::default())
        .manage(db::SqlFileState::default())
        .manage(std::sync::Arc::new(db::sql_library::SqlLibraryWatcherRegistry::default()))
        .manage(localterm::LocalTermManager::default())
        .manage(vncconn::VncManager::default())
        .invoke_handler(tauri::generate_handler![
            agent::local_files::agent_set_workspace,
            optical::optical_status,
            installation::installation_settings,
            optical::optical_unlock,
            optical::optical_lock,
            optical::optical_check,
            optical::optical_cancel,
            optical::optical_read,
            ssh::conn::ssh_connect,
            ssh::conn::ssh_disconnect,
            ssh::conn::ssh_trust_host,
            ssh::conn::ssh_test,
            ssh::import::import_ssh_config,
            ssh::term::term_open,
            ssh::term::term_write,
            ssh::term::term_resize,
            ssh::term::term_close,
            ssh::sftp::sftp_list,
            ssh::sftp::sftp_realpath,
            ssh::sftp::sftp_download,
            ssh::sftp::sftp_upload,
            ssh::sftp::sftp_transfer_cancel,
            ssh::sftp::sftp_mkdir,
            ssh::sftp::sftp_rename,
            ssh::sftp::sftp_delete,
            ssh::sftp::sftp_touch,
            ssh::sftp::sftp_read_file,
            ssh::sftp::sftp_write_file,
            localterm::term_open_local,
            localterm::term_open_mosh,
            localterm::term_open_serial,
            localterm::term_open_telnet,
            localterm::serial_list_ports,
            localterm::term_local_ready,
            localterm::term_local_write,
            localterm::term_local_resize,
            localterm::term_local_close,
            vncconn::vnc_connect,
            vncconn::vnc_pointer,
            vncconn::vnc_key,
            vncconn::vnc_close,
            rdp::rdp_launch,
            ssh::tunnel::tunnel_defaults,
            ssh::tunnel::tunnel_open,
            ssh::tunnel::tunnel_close,
            ssh::tunnel::tunnel_list,
            ssh::monitor::monitor_start,
            ssh::monitor::monitor_stop,
            ssh::monitor::ssh_sysinfo,
            ssh::exec::ssh_agent_probe,
            ssh::monitor::ssh_detect_os,
            ssh::multiexec::multiexec_run,
            automation::commands::automation_list_tasks,
            automation::commands::automation_create_task,
            automation::commands::automation_delete_task,
            automation::commands::automation_set_task_enabled,
            automation::commands::automation_list_skills,
            automation::commands::automation_import_skill,
            automation::commands::automation_install_skill,
            automation::commands::automation_delete_skill,
            automation::commands::automation_render_skill,
            automation::commands::automation_duplicate_skill,
            automation::web_search::automation_search_config,
            automation::commands::automation_rollback_skill,
            automation::commands::automation_set_skill_enabled,
            automation::commands::automation_list_mcps,
            automation::commands::automation_add_mcp,
            automation::commands::automation_delete_mcp,
            automation::commands::automation_test_mcp,
            automation::commands::automation_list_prompt_history,
            automation::commands::automation_clear_prompt_history,
            automation::commands::automation_delete_prompt_history,
            automation::commands::automation_task_results,
            automation::commands::automation_set_provider,
            automation::commands::automation_set_active_target,
            automation::commands::automation_scheduler_heartbeat,
            automation::commands::automation_read_skill_file,
            db::commands::db_connect,
            db::commands::db_test_connection,
            db::commands::db_test_connection_info,
            db::commands::db_test_transport,
            db::commands::db_unlock_writes,
            db::commands::db_lock_writes,
            db::commands::db_write_unlock_state,
            db::commands::db_connection_parameters,
            db::commands::db_change_expired_password,
            db::commands::db_disconnect,
            db::commands::db_query,
            db::commands::db_cancel_query,
            db::commands::db_split_query,
            db::commands::db_open_query_session,
            db::commands::db_close_query_session,
            db::commands::db_query_session_status,
            db::commands::db_query_session_ping,
            db::commands::db_query_session_transaction,
            db::commands::db_schema,
            db::commands::db_schema_catalog,
            db::commands::db_schema_namespace,
            db::commands::db_search_objects,
            db::commands::db_cancel_metadata,
            db::commands::db_schema_columns,
            db::commands::db_column_catalog,
            db::commands::db_schema_functions,
            db::commands::db_table_structure,
            db::commands::db_object_source,
            db::commands::db_er_model,
            db::commands::db_keyspace_info,
            db::commands::db_redis_edit,
            db::commands::db_preview_dml,
            db::commands::db_apply_edits,
            db::commands::db_exec_batch,
            db::commands::db_drop_object,
            db::commands::db_drop_table_child_object,
            db::commands::db_rename_object,
            db::commands::db_truncate_table,
            db::commands::db_duplicate_table_structure,
            db::commands::db_save_object_source,
            db::commands::db_query_page,
            db::commands::db_table_preview,
            db::commands::db_table_query,
            db::commands::db_read_large_value_chunk,
            db::commands::db_download_large_value,
            db::commands::db_release_large_value,
            db::commands::db_explain,
            db::commands::db_history,
            db::commands::db_clear_history,
            db::commands::db_delete_history,
            db::commands::db_delete_history_for_profile,
            db::commands::db_snippets,
            db::commands::db_save_snippet,
            db::commands::export_file,
            db::commands::db_export_xlsx,
            db::commands::db_export_database,
            db::commands::db_import_preview,
            db::commands::db_import_table,
            db::commands::db_transfer_table,
            db::commands::db_sql_file_preview,
            db::commands::db_run_sql_file,
            db::commands::db_cancel_sql_file,
            db::commands::jdbc_driver_status,
            db::commands::jdbc_download_driver,
            db::commands::jdbc_import_driver,
            db::commands::jdbc_open_drivers_dir,
            mcp::mcp_start,
            mcp::mcp_stop,
            mcp::mcp_status,
            mcp::mcp_sync_targets,
            mcp::mcp_set_whitelist,
            mcp::mcp_recent_logs,
            mcp::mcp_live_log_subscribe,
            mcp::mcp_live_log_unsubscribe,
            mcp::mcp_token_refresh,
            scan::commands::scan_start,
            scan::commands::scan_cancel,
            scan::commands::scan_read_text_file,
            diagnostics::diagnostics_log,
            diagnostics::diagnostics_log_dir,
            runtime_diagnostics::diagnostics_runtime_log,
            runtime_diagnostics::diagnostics_open_dir,
            agent::commands::agent_start_turn,
            agent::commands::agent_respond,
            agent::commands::agent_cancel,
            // ── WU-05: DataGrid editability & conditional batch update ───────
            db::commands::db_analyze_query_editability,
            db::commands::db_execute_conditional_update,
            // ── WU-07: DML change preview & SELECT * wildcard expansion ──────
            db::commands::db_preview_dml_changes,
            db::commands::db_expand_wildcard,
            // ── WU-08: SQL file library & dual-mode full-DB search ───────────
            db::commands::db_sql_lib_list,
            db::commands::db_sql_lib_save_file,
            db::commands::db_sql_lib_delete_file,
            db::commands::db_sql_lib_save_folder,
            db::commands::db_sql_lib_search_content,
            db::commands::db_sql_lib_watch_dir,
            db::commands::db_search_data,
            db::commands::db_search_structure,
            // ── WU-06: DataGrid distinct values & foreign-key preview ────────
            db::commands::db_column_distinct_values,
            db::commands::db_fetch_fk_preview,
            // ── WU-09: Native DDL, extended objects, deps/stats & admin ops ──
            db::commands::db_table_ddl,
            db::commands::db_list_extended_objects,
            db::commands::db_object_dependencies,
            db::commands::db_table_stats,
            db::commands::db_create_database,
            db::commands::db_drop_database,
            db::commands::db_alter_database,
            db::commands::db_attach_database,
            db::commands::db_create_schema,
            db::commands::db_drop_schema,
            db::commands::db_empty_table,
            db::commands::db_duplicate_table_with_data,
            db::commands::db_refresh_materialized_view,
            db::commands::db_vacuum_table,
            db::commands::db_execute_procedure,
            // ── WU-11: Schema Diff topology compare & tamper-proof plan deploy ──
            db::commands::db_prepare_schema_diff,
            db::commands::db_build_schema_sync_plan,
            db::commands::db_deploy_schema_sync,
            // ── WU-13: Unified data jobs & streaming export ──────────────────
            db::commands::db_task_history_list,
            db::commands::db_task_cancel,
            db::commands::db_start_export,
            // ── WU-10: Table create & multi-change alter / SQLite safe rebuild ─
            db::commands::db_preview_create_table,
            db::commands::db_apply_create_table,
            db::commands::db_preview_table_alter,
            db::commands::db_apply_table_alter,
            // ── WU-12: Batch multi-table streaming Data Compare ──────────────
            db::commands::db_data_compare_batch,
            db::commands::db_build_data_compare_sync_sql,
            db::commands::db_apply_data_compare_sync,
            // ── WU-15: Multi-object transfer & query-result transfer ─────────
            db::commands::db_plan_transfer,
            db::commands::db_start_transfer,
            db::commands::db_transfer_query_result,
            // ── WU-14: Import DDL preview, SQL dump table inspection & multi-file SQL ─
            db::commands::db_preview_import_ddl,
            db::commands::db_inspect_sql_file_tables,
            db::commands::db_run_sql_files
        ])
        .on_window_event(|window, event| {
            #[cfg(desktop)]
            if window.label() == MAIN_WINDOW_LABEL {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    runtime_diagnostics::record("window-close-to-tray", serde_json::json!({}));
                    api.prevent_close();
                    runtime_diagnostics::record_result("window-hide", &window.hide());
                } else if matches!(event, tauri::WindowEvent::Destroyed) {
                    runtime_diagnostics::record("window-destroyed", serde_json::json!({}));
                }
            }
        })
        .setup(|app| {
            use tauri::Manager;
            runtime_diagnostics::record("setup-start", serde_json::json!({}));
            #[cfg(windows)]
            if let Some(window) = app.get_webview_window("main") {
                runtime_diagnostics::attach_webview_diagnostics(&window);
            }
            app.manage(optical::OpticalState::from_installation(app.path().app_data_dir()?.join("optical.hash")));
            app.manage(installation::InstallationSettings::from_installation());
            // Automation workbench storage (tasks / skills / MCP / prompt history)
            // rooted at <app_data>/automation.
            {
                use tauri::Manager;
                let auto_dir = app
                    .path()
                    .app_data_dir()
                    .unwrap_or_else(|_| std::env::temp_dir())
                    .join("automation");
                let store = std::sync::Arc::new(
                    automation::AutomationStore::open(&auto_dir).with_builtins(),
                );
                let history = std::sync::Arc::new(automation::PromptHistoryStore::open(&auto_dir));
                let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build()?;
                let client =
                    std::sync::Arc::new(automation::mcp_client::McpClient::new(http.clone()));
                let results: automation::dispatcher::TaskResults =
                    std::sync::Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new()));
                let provider =
                    std::sync::Arc::new(automation::dispatcher::SessionProviderConfig::default());
                let active_target: automation::task_router::ActiveTarget =
                    std::sync::Arc::new(parking_lot::RwLock::new(None));
                // The scheduler dispatcher reuses the managed live-SSH sessions
                // and Agent runtime, so fired shell tasks run on already
                // authenticated sessions and prompt tasks through the Agent
                // runtime — no secrets ever stored.
                let sessions = app
                    .state::<std::sync::Arc<ssh::manager::SessionManager>>()
                    .inner()
                    .clone();
                let runtime = app
                    .state::<std::sync::Arc<agent::AgentRuntime>>()
                    .inner()
                    .clone();
                // Backend tools are wired into the Agent runtime globally, so the
                // in-app Agent panel can call BOTH task-CRUD tools and external-MCP
                // tools. The scheduler scopes MCP tools per task via a scoped router.
                let mut routers: Vec<std::sync::Arc<dyn agent::engine::ToolRouter>> = vec![
                        std::sync::Arc::new(automation::task_router::TaskRouter::new(
                            store.clone(),
                            active_target.clone(),
                        )),
                        std::sync::Arc::new(automation::McpRouter::new(
                            store.clone(),
                            client.clone(),
                        )),
                ];
                let search = std::sync::Arc::new(automation::web_search::WebSearch::new()?);
                app.manage(search.clone());
                routers.push(search);
                runtime.set_tool_router(std::sync::Arc::new(automation::CompositeRouter::new(routers)));
                let app_handle = app.handle().clone();
                let dispatcher = std::sync::Arc::new(
                    automation::dispatcher::AutomationDispatcher::new(
                        store.clone(),
                        sessions,
                        runtime,
                        history.clone(),
                        provider.clone(),
                        results.clone(),
                        client.clone(),
                    )
                    .with_on_run({
                        let app_handle = app_handle.clone();
                        std::sync::Arc::new(move |info| {
                            use tauri::Emitter;
                            let _ = app_handle.emit("automation://task-run", info);
                        })
                    }),
                );
                let scheduler = std::sync::Arc::new(automation::scheduler::Scheduler::new(
                    store.clone(),
                    dispatcher,
                ));
                // `tauri::async_runtime::spawn` runs the loop inside the Tokio
                // runtime (a bare `tokio::spawn` would panic in setup).
                let scheduler_loop = scheduler.clone();
                tauri::async_runtime::spawn(async move {
                    scheduler_loop.run(std::time::Duration::from_secs(1)).await
                });
                app.manage(automation::commands::AutomationService {
                    store,
                    history,
                    client,
                    http,
                    results,
                    provider,
                    active_target,
                    scheduler,
                });
            }
            // Default the JDBC sidecar's driver-JAR directory to
            // <app_data>/jdbc/drivers (created if missing) unless the user
            // overrode CATIO_JDBC_DRIVERS_DIR. JDBC engines load their
            // user-supplied driver JARs from here; this realises the documented
            // default so packaged installs work without manual env setup.
            if std::env::var_os("CATIO_JDBC_DRIVERS_DIR").is_none() {
                use tauri::Manager;
                if let Ok(dir) = app.path().app_data_dir() {
                    let drivers = dir.join("jdbc").join("drivers");
                    let _ = std::fs::create_dir_all(&drivers);
                    std::env::set_var("CATIO_JDBC_DRIVERS_DIR", drivers);
                }
            }
            // 把打包进资源目录的 sidecar 插件 jar 暴露给 plugin_jar_path()
            // （它优先读取 CATIO_JDBC_PLUGIN_JAR）。开发态该资源不存在时无副作用，
            // 仍走 CARGO_MANIFEST_DIR 下的构建产物回退。
            if std::env::var_os("CATIO_JDBC_PLUGIN_JAR").is_none() {
                use tauri::path::BaseDirectory;
                use tauri::Manager;
                if let Ok(jar) = app
                    .path()
                    .resolve("catio-jdbc-plugin.jar", BaseDirectory::Resource)
                {
                    // 仅当资源 jar 存在且非空才注入——避免 0 字节占位/损坏 jar 让运行时
                    // 报模糊的 Java 错误，而不是清晰的"jar not found"。
                    let usable = std::fs::metadata(&jar)
                        .map(|m| m.is_file() && m.len() > 0)
                        .unwrap_or(false);
                    if usable {
                        std::env::set_var("CATIO_JDBC_PLUGIN_JAR", jar);
                    }
                }
            }
            #[cfg(desktop)]
            setup_system_tray(app)?;
            runtime_diagnostics::record("setup-complete", serde_json::json!({}));
            Ok(())
        })
        .build(context);

    let app = match app {
        Ok(app) => app,
        Err(error) => {
            runtime_diagnostics::record_result("application-build-failed", &Err::<(), _>(error));
            std::process::exit(1);
        }
    };

    app.run(|_app, _event| {
        match &_event {
            tauri::RunEvent::Ready => {
                runtime_diagnostics::record("application-ready", serde_json::json!({}));
                runtime_diagnostics::observe_startup(_app.clone());
            }
            tauri::RunEvent::ExitRequested { code, .. } => runtime_diagnostics::record("exit-requested", serde_json::json!({"code": code})),
            tauri::RunEvent::Exit => runtime_diagnostics::record("process-exit", serde_json::json!({})),
            _ => {}
        }
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } = _event
        {
            show_main_window(_app);
        }
    });
}
