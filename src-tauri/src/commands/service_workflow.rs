//! 服务启停编排的**单一入口**（审计 ARCH-7②：启停编排在 MCP / Tauri / 前端三处各写一遍）。
//!
//! 此前「端口预检 → 启动 → 挂文件监听 → 统计项目内其他未运行服务」在 `mcp.rs` 的
//! `tool_start_service` 与前端 `stores/serviceActions.ts` 里各有一份；改一处忘另一处就会
//! 出现"MCP 启动会挂监听、界面启动不会"这类只在一个入口复现的分叉。
//!
//! 现在所有入口都走这里：
//! - Tauri 命令 `*_workflow`（供前端 `processApi` 调用）；
//! - MCP 语义工具（`tool_start_service` / `tool_stop_service` / `tool_restart_service` /
//!   `tool_start_project`）直接调用 `*_flow` 函数。
//!
//! 低层的 `commands::process::start_service` 等仍是**原语**（只做进程动作，不碰文件监听）。

use std::collections::HashSet;

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::core::ports::PortConflict;
use crate::AppState;

/// 单服务启动工作流的结果。
#[derive(Debug, Clone, Serialize)]
pub struct StartServiceOutcome {
    /// 是否已发起启动（端口冲突时 false——**没有启动**）
    pub started: bool,
    /// 端口被占用时非空；由调用方决定如何呈现（界面弹框 / MCP 返回占用信息）
    pub port_conflict: Option<PortConflict>,
    /// 启动成功后挂文件监听失败的原因（不影响启动结论）
    pub watch_error: Option<String>,
    /// 项目里其他已启用但当前没在运行的服务名（单服务启动时提示用）
    pub other_enabled_not_running: Vec<String>,
}

/// 项目批量启动工作流的结果。
#[derive(Debug, Clone, Serialize)]
pub struct StartProjectOutcome {
    pub errors: Vec<String>,
    pub cancelled: bool,
    /// 项目启动后挂项目级文件监听失败的原因（不影响启动结论）
    pub watch_error: Option<String>,
}

/// 查服务所属项目（挂/摘监听需要项目维度）。
fn project_of(app: &AppHandle, service_id: &str) -> Result<Option<String>, String> {
    let state = app.state::<AppState>();
    Ok(crate::database::service_store::service_project_and_name(&state.db, service_id)?
        .map(|(pid, _)| pid))
}

/// 启动成功后把该服务的文件监听挂上；失败只留痕、不回滚启动。
async fn attach_service_watch(
    app: &AppHandle,
    project_id: Option<&str>,
    service_id: &str,
) -> Option<String> {
    let project_id = project_id?;
    match crate::commands::watcher::start_watching(
        app.clone(),
        project_id.to_string(),
        Some(service_id.to_string()),
    )
    .await
    {
        Ok(()) => None,
        Err(e) => {
            log::warn!("[workflow] 启动服务 {} 后挂文件监听失败: {}", service_id, e);
            Some(e)
        }
    }
}

/// 单服务启动的统一工作流：端口预检 → 启动 → 成功后挂该服务的文件监听 → 统计其他未运行服务。
///
/// `prechecked=true` 表示调用方（界面）已经弹过端口冲突对话框并得到用户「仍然尝试」的确认，
/// 跳过预检直接启动——否则 UI 的「仍然尝试」会被这里的预检再次拦下。
pub async fn start_service_flow(
    app: &AppHandle,
    service_id: &str,
    prechecked: bool,
) -> Result<StartServiceOutcome, String> {
    let state = app.state::<AppState>();
    let Some((project_id, name)) =
        crate::database::service_store::service_project_and_name(&state.db, service_id)?
    else {
        return Err(format!("服务不存在: {}", service_id));
    };

    if !prechecked {
        // 与 UI 的启动前预检同一口径：端口被占时**不 spawn**，直接把占用进程交回调用方。
        // **绝不自动结束占用进程**——由用户决定怎么处理。
        match crate::commands::process::check_service_start_conflict(
            app.clone(),
            service_id.to_string(),
        )
        .await
        {
            Ok(Some(conflict)) => {
                let who = conflict
                    .occupants
                    .iter()
                    .map(|o| format!("{} (PID {})", o.name, o.pid))
                    .collect::<Vec<_>>()
                    .join("、");
                log::warn!(
                    "[workflow] 启动服务 {} ({}) 端口冲突: port={}, occupants={}",
                    name,
                    service_id,
                    conflict.port,
                    who
                );
                return Ok(StartServiceOutcome {
                    started: false,
                    port_conflict: Some(conflict),
                    watch_error: None,
                    other_enabled_not_running: Vec::new(),
                });
            }
            Ok(None) => {}
            Err(e) => {
                // 预检失败不阻断启动（与界面同口径）；真正的失败会在 wait_for_ready 里带日志
                log::warn!("[workflow] 启动前端口预检失败（继续启动）: {}", e);
            }
        }
    }

    crate::commands::process::start_service(app.clone(), service_id.to_string()).await?;

    // 启动成功后挂上该服务的文件监听（restart_mode 为 1/2 且配置了监听路径才真正生效）。
    let watch_error = attach_service_watch(app, Some(&project_id), service_id).await;

    // 单服务启动最容易漏掉"项目里其他已启用服务还没起"：直接回给调用方，
    // 让它判断用户是不是要启动整个项目，而不是只报告这一个服务成功。
    let running: HashSet<String> = state
        .process_mgr
        .running()
        .into_iter()
        .map(|(_, id, _)| id)
        .collect();
    let other_enabled_not_running: Vec<String> = state
        .db
        .with_conn(|conn| crate::database::query_services_by_project(conn, &project_id))
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.enabled && s.id != service_id && !running.contains(&s.id))
        .map(|s| s.name)
        .collect();

    log::info!(
        "[workflow] 已启动服务 {} ({})（项目内其他已启用未运行 {} 个）",
        name,
        service_id,
        other_enabled_not_running.len()
    );
    Ok(StartServiceOutcome {
        started: true,
        port_conflict: None,
        watch_error,
        other_enabled_not_running,
    })
}

/// 项目批量启动的统一工作流：启动全部已启用服务 → 未被取消时挂项目级文件监听。
pub async fn start_project_flow(
    app: &AppHandle,
    project_id: &str,
) -> Result<StartProjectOutcome, String> {
    let result = crate::commands::process::start_project_services(
        app.clone(),
        project_id.to_string(),
    )
    .await?;
    // 被停止取消时不能开监听：停止已把它关掉，再开会留下"已停止仍在监听"的残留。
    let watch_error = if result.cancelled {
        None
    } else {
        match crate::commands::watcher::start_watching(app.clone(), project_id.to_string(), None)
            .await
        {
            Ok(()) => None,
            Err(e) => {
                log::warn!("[workflow] 启动项目 {} 后挂文件监听失败: {}", project_id, e);
                Some(e)
            }
        }
    };
    Ok(StartProjectOutcome {
        errors: result.errors,
        cancelled: result.cancelled,
        watch_error,
    })
}

/// 单服务停止工作流：停进程 → 移除该服务的文件监听。
///
/// 监听移除失败不把停止判失败（进程已经停了）；留痕即可——原先前端在
/// `stopSingleService` 里另调 `watchApi.stop`，MCP 的 `tool_stop_service` 则**没调**，
/// 于是 MCP 停掉的服务仍会被监听并在改文件时弹「需要重启」。
pub async fn stop_service_flow(app: &AppHandle, service_id: &str) -> Result<(), String> {
    let project_id = project_of(app, service_id)?;
    crate::commands::process::stop_service(app.clone(), service_id.to_string()).await?;
    if let Some(pid) = project_id {
        if let Err(e) = crate::commands::watcher::stop_watching(
            app.clone(),
            pid,
            Some(service_id.to_string()),
        )
        .await
        {
            log::warn!(
                "[workflow] 停止服务 {} 后移除文件监听失败: {}",
                service_id,
                e
            );
        }
    }
    Ok(())
}

/// 构建并重启工作流：`build_and_restart_service`（先停 → 构建 → 成功才启动）→ 挂监听。
///
/// 返回 `watch_error`（挂监听失败原因，不影响"已启动"结论）。
pub async fn build_restart_service_flow(
    app: &AppHandle,
    service_id: &str,
) -> Result<Option<String>, crate::error::AppError> {
    let project_id = project_of(app, service_id)?;
    crate::commands::process::build_and_restart_service(app.clone(), service_id.to_string()).await?;
    Ok(attach_service_watch(app, project_id.as_deref(), service_id).await)
}

/// 构建并启动工作流（仅未运行且配置了构建命令的服务）→ 成功后挂监听。
pub async fn build_start_service_flow(
    app: &AppHandle,
    service_id: &str,
) -> Result<Option<String>, crate::error::AppError> {
    let project_id = project_of(app, service_id)?;
    crate::commands::process::build_and_start_service(app.clone(), service_id.to_string()).await?;
    Ok(attach_service_watch(app, project_id.as_deref(), service_id).await)
}

/// 纯重启工作流（不构建）→ 成功后挂监听。
pub async fn restart_service_flow(
    app: &AppHandle,
    service_id: &str,
) -> Result<Option<String>, String> {
    let project_id = project_of(app, service_id)?;
    crate::commands::process::restart_service(app.clone(), service_id.to_string()).await?;
    Ok(attach_service_watch(app, project_id.as_deref(), service_id).await)
}

// ─── Tauri 命令（前端统一走这里） ────────────────────────────

/// 单服务启动（统一工作流）。`prechecked=true` = 界面已确认过端口冲突、跳过预检。
#[tauri::command]
pub async fn start_service_workflow(
    app: AppHandle,
    service_id: String,
    prechecked: Option<bool>,
) -> Result<StartServiceOutcome, String> {
    if service_id.trim().is_empty() {
        return Err("服务ID不能为空".into());
    }
    start_service_flow(&app, &service_id, prechecked.unwrap_or(false)).await
}

/// 项目批量启动（统一工作流：含项目级文件监听）。
#[tauri::command]
pub async fn start_project_workflow(
    app: AppHandle,
    project_id: String,
) -> Result<StartProjectOutcome, String> {
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    start_project_flow(&app, &project_id).await
}

/// 单服务停止（统一工作流：含移除该服务的文件监听）。
#[tauri::command]
pub async fn stop_service_workflow(app: AppHandle, service_id: String) -> Result<(), String> {
    if service_id.trim().is_empty() {
        return Err("服务ID不能为空".into());
    }
    stop_service_flow(&app, &service_id).await
}

/// 构建并重启（统一工作流：含挂监听）。
#[tauri::command]
pub async fn build_restart_service_workflow(
    app: AppHandle,
    service_id: String,
) -> Result<Option<String>, crate::error::AppError> {
    if service_id.trim().is_empty() {
        return Err("服务ID不能为空".into());
    }
    build_restart_service_flow(&app, &service_id).await
}

/// 构建并启动（统一工作流：含挂监听）。
#[tauri::command]
pub async fn build_start_service_workflow(
    app: AppHandle,
    service_id: String,
) -> Result<Option<String>, crate::error::AppError> {
    if service_id.trim().is_empty() {
        return Err("服务ID不能为空".into());
    }
    build_start_service_flow(&app, &service_id).await
}

/// 纯重启（统一工作流：含挂监听）。
#[tauri::command]
pub async fn restart_service_workflow(
    app: AppHandle,
    service_id: String,
) -> Result<Option<String>, String> {
    if service_id.trim().is_empty() {
        return Err("服务ID不能为空".into());
    }
    restart_service_flow(&app, &service_id).await
}
