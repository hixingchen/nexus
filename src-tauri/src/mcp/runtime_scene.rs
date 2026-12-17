//! dsh 会话的「现场摘要」：把运行中/失败服务、端口、失败时刻格式化成注入给模型的文本。
//! 从 mcp.rs 拆出（审计 ARCH：mcp.rs 原 4300 行上帝模块）。
use super::*;

/// 现场摘要的一行（顺序 = 服务列表顺序，即 `sort_index`）。
pub(super) struct RuntimeSceneEntry<'a> {
    pub(super) name: &'a str,
    pub(super) enabled: bool,
    pub(super) state: RuntimeSceneState<'a>,
}

pub(super) enum RuntimeSceneState<'a> {
    Running {
        phase: &'a str,
        ports: &'a [u16],
    },
    Failed {
        exit_code: Option<i32>,
        /// 已转成本地时间；空串 = 时间戳解析失败（正文省略该段）
        clock: String,
        port_conflict: Option<&'a crate::core::ports::PortConflict>,
    },
    Stopped,
}

/// 注入用的项目现场摘要。
///
/// 稳定性要求（直接决定 token）：文本只能在**服务状态真正变化**时变化。
/// dsh 会拿每次组装出的上下文与已提交快照做深度比较，文本一变就多提交一份
/// system-reminder。因此这里只用状态自带的信息（失败时刻来自失败事件本身），
/// **绝不放"生成时刻"这类每轮都会变的值**。
pub(super) fn format_runtime_scene(entries: &[RuntimeSceneEntry<'_>]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let shown = entries.len().min(RUNTIME_SCENE_MAX_SERVICES);
    let mut out = String::from("## 项目现场（Nexus 自动注入）\n");
    for entry in &entries[..shown] {
        out.push_str("- ");
        out.push_str(entry.name);
        out.push_str(": ");
        match &entry.state {
            RuntimeSceneState::Running { phase, ports } => {
                out.push_str(match *phase {
                    "starting" => "启动中",
                    "unready" => "运行中（就绪检查未通过）",
                    "ready" => "运行中（ready）",
                    _ => "运行中",
                });
                if !ports.is_empty() {
                    out.push_str("，端口 ");
                    let shown_ports: Vec<String> = ports
                        .iter()
                        .take(RUNTIME_SCENE_MAX_PORTS)
                        .map(|p| p.to_string())
                        .collect();
                    out.push_str(&shown_ports.join("/"));
                    if ports.len() > RUNTIME_SCENE_MAX_PORTS {
                        out.push_str(" 等");
                    }
                }
            }
            RuntimeSceneState::Failed {
                exit_code,
                clock,
                port_conflict,
            } => {
                match exit_code {
                    Some(code) => out.push_str(&format!("失败（退出码 {code}）")),
                    None => out.push_str("失败（启动失败，进程没有起来）"),
                }
                if !clock.is_empty() {
                    out.push_str(&format!("，发生于 {clock}"));
                }
                if let Some(conflict) = port_conflict {
                    out.push('，');
                    out.push_str(&port_conflict_summary(conflict));
                }
            }
            RuntimeSceneState::Stopped => {
                out.push_str(if entry.enabled {
                    "已停止"
                } else {
                    "已停止（未启用）"
                });
            }
        }
        out.push('\n');
    }
    if entries.len() > shown {
        out.push_str(&format!("- 另有 {} 个服务未列出\n", entries.len() - shown));
    }
    out.push_str(
        "以上为缓存快照，可能过期；精确现状请用 get_running，失败详情用 get_service_logs。",
    );
    out
}

/// 端口冲突的一句话摘要（与界面失败卡片同一口径：哪个端口被谁占着）。
pub(super) fn port_conflict_summary(conflict: &crate::core::ports::PortConflict) -> String {
    let who = conflict
        .occupants
        .iter()
        .map(|o| format!("{} (PID {})", o.name, o.pid))
        .collect::<Vec<_>>()
        .join("、");
    if who.is_empty() {
        format!("端口 {} 被占用", conflict.port)
    } else {
        format!("端口 {} 被 {} 占用", conflict.port, who)
    }
}

/// 失败时刻的本地时间（与界面展示同口径）；解析失败给空串，正文自然省略。
pub(super) fn failure_clock(ts: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

/// 生成当前项目的现场摘要；任何一步失败都返回空串（调用方退回只注入知识目录）。
pub(super) async fn runtime_scene(app: &tauri::AppHandle, project: &BoundProject) -> String {
    let services = {
        let state = app.state::<AppState>();
        match state
            .db
            .with_conn(|conn| crate::database::query_services_by_project(conn, &project.id))
        {
            Ok(services) => services,
            Err(e) => {
                log::warn!("[mcp] 生成项目现场摘要失败（查询服务）: {}", e);
                return String::new();
            }
        }
    };
    if services.is_empty() {
        return String::new();
    }
    // 复用 `get_running`：与界面轮询、`get_running` 工具同一口径（含就绪探测与开机服务合并）。
    // 有超时保护：插件整次请求 1.5 秒超时，这里不能成为拖慢注入的那一段。
    let status = match tokio::time::timeout(
        std::time::Duration::from_millis(RUNTIME_SCENE_TIMEOUT_MS),
        crate::commands::process::get_running(app.clone()),
    )
    .await
    {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            log::warn!("[mcp] 生成项目现场摘要失败（运行状态）: {}", e);
            return String::new();
        }
        Err(_) => {
            log::warn!(
                "[mcp] 生成项目现场摘要超时（>{}ms），本轮只注入知识目录",
                RUNTIME_SCENE_TIMEOUT_MS
            );
            return String::new();
        }
    };
    format_runtime_scene(&scene_entries(&services, &status))
}

/// 服务配置 + 运行状态 → 摘要行（纯函数，便于单测）。
///
/// 同一服务同时出现在 running 与 failed 时以 running 为准：失败列表可能保留
/// 上一次的失败记录，而当前进程确实活着。
pub(super) fn scene_entries<'a>(
    services: &'a [crate::models::Service],
    status: &'a crate::commands::process::ProcessStatus,
) -> Vec<RuntimeSceneEntry<'a>> {
    let running: HashMap<&str, &crate::commands::process::RunningService> = status
        .running
        .iter()
        .map(|r| (r.service_id.as_str(), r))
        .collect();
    let failed: HashMap<&str, &crate::core::process::FailedService> = status
        .failed
        .iter()
        .map(|f| (f.service_id.as_str(), f))
        .collect();
    services
        .iter()
        .map(|service| {
            let state = if let Some(running) = running.get(service.id.as_str()) {
                RuntimeSceneState::Running {
                    phase: running.phase.as_str(),
                    ports: &running.listening_ports,
                }
            } else if let Some(failed) = failed.get(service.id.as_str()) {
                RuntimeSceneState::Failed {
                    exit_code: failed.exit_code,
                    clock: failure_clock(&failed.timestamp),
                    port_conflict: failed.port_conflict.as_ref(),
                }
            } else {
                RuntimeSceneState::Stopped
            };
            RuntimeSceneEntry {
                name: &service.name,
                enabled: service.enabled,
                state,
            }
        })
        .collect()
}
