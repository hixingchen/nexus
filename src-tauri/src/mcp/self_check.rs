//! 回合收尾自检：等重启服务落定、失败日志摘录、结果写回下一轮上下文并弹通知。
//! 从 mcp.rs 拆出。
use super::*;

/// 回合收尾自检的单个服务结果。
pub(super) enum SelfCheckOutcome {
    Ready { ports: Vec<u16> },
    /// 进程在运行，但就绪检查未通过（见服务配置的 health_check）
    Unready,
    Failed { reason: String, excerpt: Vec<String> },
    /// 自检窗口内没等到结论（仍在启动，或状态读取失败）
    Timeout,
}

/// 一次「AI 改动后重启」的自检结果。
pub(super) struct SelfCheckReport {
    /// 自检完成时刻（本地时间）。这是一次性快照，允许带时间戳；现场摘要则相反，
    /// 只在状态真正变化时才变（见 `format_runtime_scene`）。
    pub(super) checked_at: String,
    /// (service_id, service_name, outcome)，顺序 = 重启顺序
    pub(super) outcomes: Vec<(String, String, SelfCheckOutcome)>,
    /// 命中但因未运行/构建中被跳过的服务数
    pub(super) skipped: usize,
}

/// 生成下一轮注入用的自检摘要；没有任何重启结果时返回空串（不贡献上下文）。
pub(super) fn format_self_check(report: &SelfCheckReport) -> String {
    if report.outcomes.is_empty() {
        return String::new();
    }
    let mut out = String::from("## 上一轮 AI 改动后的自检（Nexus 自动注入）\n");
    out.push_str(&format!(
        "- 自检于 {}（一次性快照；当前状态以上方《项目现场》或 get_running 为准）\n",
        report.checked_at
    ));
    for (_, name, outcome) in &report.outcomes {
        match outcome {
            SelfCheckOutcome::Ready { ports } => {
                out.push_str(&format!("- 重启 {name}：已就绪"));
                if !ports.is_empty() {
                    let shown: Vec<String> = ports
                        .iter()
                        .take(RUNTIME_SCENE_MAX_PORTS)
                        .map(u16::to_string)
                        .collect();
                    out.push_str(&format!("，端口 {}", shown.join("/")));
                    if ports.len() > RUNTIME_SCENE_MAX_PORTS {
                        out.push_str(" 等");
                    }
                }
                out.push('\n');
            }
            SelfCheckOutcome::Unready => {
                out.push_str(&format!("- 重启 {name}：进程在运行，但就绪检查未通过\n"));
            }
            SelfCheckOutcome::Failed { reason, excerpt } => {
                out.push_str(&format!("- 重启 {name}：启动失败。{}\n", reason));
                if !excerpt.is_empty() {
                    out.push_str("  错误摘录：\n");
                    for line in excerpt {
                        out.push_str("    ");
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
            SelfCheckOutcome::Timeout => {
                out.push_str(&format!(
                    "- 重启 {name}：自检超时，仍未确认就绪（可能仍在构建/启动）\n"
                ));
            }
        }
    }
    if report.skipped > 0 {
        out.push_str(&format!(
            "- 另有 {} 个命中的服务未重启（未运行或仍在构建中）\n",
            report.skipped
        ));
    }
    out
}

/// 自检结果 → 界面提示的一句话结论（level, title, detail）。
pub(super) fn self_check_notice(report: &SelfCheckReport) -> (&'static str, String, String) {
    let failed: Vec<&str> = report
        .outcomes
        .iter()
        .filter(|(_, _, outcome)| matches!(outcome, SelfCheckOutcome::Failed { .. }))
        .map(|(_, name, _)| name.as_str())
        .collect();
    let uncertain: Vec<&str> = report
        .outcomes
        .iter()
        .filter(|(_, _, outcome)| {
            matches!(
                outcome,
                SelfCheckOutcome::Unready | SelfCheckOutcome::Timeout
            )
        })
        .map(|(_, name, _)| name.as_str())
        .collect();
    let restarted: Vec<&str> = report
        .outcomes
        .iter()
        .map(|(_, name, _)| name.as_str())
        .collect();
    if !failed.is_empty() {
        return (
            "error",
            format!("AI 改动后重启失败：{}", failed.join("、")),
            "错误摘录已写入下一轮 AI 上下文；完整输出见该服务的日志面板。".to_string(),
        );
    }
    if !uncertain.is_empty() {
        return (
            "warning",
            format!("AI 改动后重启未确认就绪：{}", uncertain.join("、")),
            "进程在运行，但就绪检查未通过或自检超时；结果已写入下一轮 AI 上下文。".to_string(),
        );
    }
    (
        "success",
        format!("AI 改动后已重启：{}", restarted.join("、")),
        "服务已按改动重启并就绪；结果已写入下一轮 AI 上下文。".to_string(),
    )
}

/// 自检完成后通知界面与后台。
pub(super) fn emit_self_check(app: &tauri::AppHandle, report: &SelfCheckReport) {
    let (level, title, detail) = self_check_notice(report);
    let payload = self_check_event_payload(level, &title, &detail);
    if let Err(e) = app.emit("ai-edit-selfcheck", payload) {
        log::warn!("[mcp] 发送 AI 自检事件失败: {}", e);
    }
    // 失败时窗口可能不在前台：与崩溃通知同一条通道（点击回到主窗口）。
    // 成功/未确认保持安静——应用内 toast 已经给出提示，每轮都弹系统通知会打扰。
    if level == "error" {
        if let Err(e) = crate::commands::notify::notify_if_background(app, "error", &title, &detail)
        {
            log::warn!("[mcp] 发送 AI 自检系统通知失败: {}", e);
        }
    }
}

/// 失败记录是否发生在本轮重启之后。
///
/// 失败表可能保留上一次的旧记录（服务已重新跑起来但失败记录还在），不能把旧结论
/// 当成这次重启的结果。解析失败按"是本次"处理：宁可报出来，不静默漏掉。
pub(super) fn failure_after(
    failure: &crate::core::process::FailedService,
    started_at: chrono::DateTime<chrono::Utc>,
) -> bool {
    chrono::DateTime::parse_from_rfc3339(&failure.timestamp)
        .map(|ts| ts.with_timezone(&chrono::Utc) + chrono::Duration::seconds(5) >= started_at)
        .unwrap_or(true)
}

/// 从状态快照得出单个服务的结论。`timed_out` = 自检窗口已到，`starting` 不再等。
pub(super) fn settled_outcome(
    running: Option<&crate::commands::process::RunningService>,
    failed: Option<&crate::core::process::FailedService>,
    timed_out: bool,
) -> SelfCheckOutcome {
    if let Some(running) = running {
        if running.phase == "starting" {
            return SelfCheckOutcome::Timeout;
        }
        return match running.phase.as_str() {
            "unready" => SelfCheckOutcome::Unready,
            _ => SelfCheckOutcome::Ready {
                ports: running.listening_ports.clone(),
            },
        };
    }
    if let Some(failed) = failed {
        let mut reason = match failed.exit_code {
            Some(code) => format!("退出码 {code}"),
            None => "进程没有起来".to_string(),
        };
        if let Some(conflict) = &failed.port_conflict {
            reason.push('；');
            reason.push_str(&port_conflict_summary(conflict));
        }
        return SelfCheckOutcome::Failed {
            reason,
            excerpt: Vec::new(),
        };
    }
    // 只有超时分支会走到这里（settle 分支已保证有结论）
    debug_assert!(timed_out);
    SelfCheckOutcome::Timeout
}

/// 等刚重启的服务落定（ready/unready/failed）；返回每个服务的结论。
///
/// 与 `wait_for_ready` 同语义：秒退的服务可能既不在 running 也不在 failed，
/// 所以至少观察 2 秒再下结论；`get_running` 与界面轮询同一口径（含开机服务合并）。
pub(super) async fn wait_restarted_services(
    app: &tauri::AppHandle,
    project_id: &str,
    services: &[(String, String)],
    started_at: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String, SelfCheckOutcome)> {
    let begin = std::time::Instant::now();
    let settle_at = begin + std::time::Duration::from_secs(2);
    let deadline = begin + SELF_CHECK_TIMEOUT;
    loop {
        let status = match crate::commands::process::get_running(app.clone()).await {
            Ok(status) => status,
            Err(e) => {
                log::warn!("[mcp] 自检读取运行状态失败: {}", e);
                return services
                    .iter()
                    .map(|(id, name)| (id.clone(), name.clone(), SelfCheckOutcome::Timeout))
                    .collect();
            }
        };
        let running: HashMap<&str, &crate::commands::process::RunningService> = status
            .running
            .iter()
            .filter(|r| r.project_id == project_id)
            .map(|r| (r.service_id.as_str(), r))
            .collect();
        // 只认本次重启之后的新失败记录
        let failed: HashMap<&str, &crate::core::process::FailedService> = status
            .failed
            .iter()
            .filter(|f| failure_after(f, started_at))
            .map(|f| (f.service_id.as_str(), f))
            .collect();
        let pending = services.iter().any(|(id, _)| match running.get(id.as_str()) {
            Some(running) => running.phase == "starting",
            None => !failed.contains_key(id.as_str()),
        });
        let now = std::time::Instant::now();
        let timed_out = now >= deadline;
        if (!pending && now >= settle_at) || timed_out {
            return services
                .iter()
                .map(|(id, name)| {
                    let outcome = settled_outcome(
                        running.get(id.as_str()).copied(),
                        failed.get(id.as_str()).copied(),
                        timed_out,
                    );
                    (id.clone(), name.clone(), outcome)
                })
                .collect();
        }
        tokio::time::sleep(std::time::Duration::from_millis(SELF_CHECK_POLL_MS)).await;
    }
}

/// 失败服务的错误摘录（自检摘要用，比工具自动附带的上限更紧）。
pub(super) async fn failure_excerpt(app: &tauri::AppHandle, service_id: &str) -> Vec<String> {
    match crate::commands::process::get_service_logs(app.clone(), service_id.to_string()).await {
        Ok(logs) => {
            recent_log_excerpt(
                &logs,
                SELF_CHECK_LOG_MAX_LINES,
                SELF_CHECK_LOG_MAX_BYTES,
                SELF_CHECK_LOG_MAX_LINE_CHARS,
            )
            .0
        }
        Err(e) => {
            log::warn!("[mcp] 读取失败服务 {} 的日志失败: {}", service_id, e);
            Vec::new()
        }
    }
}

/// 把重启结果整理成自检报告：等重启服务落定，再补齐失败服务的错误摘录。
pub(super) async fn build_self_check_report(
    app: &tauri::AppHandle,
    project: &BoundProject,
    restart: &Value,
    started_at: chrono::DateTime<chrono::Utc>,
) -> SelfCheckReport {
    let list = |key: &str| {
        restart
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let restarted: Vec<(String, String)> = list("restarted")
        .iter()
        .filter_map(|item| {
            Some((
                item.get("id")?.as_str()?.to_string(),
                item.get("name")?.as_str()?.to_string(),
            ))
        })
        .collect();
    let mut outcomes = if restarted.is_empty() {
        Vec::new()
    } else {
        wait_restarted_services(app, &project.id, &restarted, started_at).await
    };
    // 重启调用本身失败（构建失败、停止失败等）：原因直接取返回的错误
    for item in list("failed") {
        let (Some(id), Some(name)) = (
            item.get("id").and_then(Value::as_str),
            item.get("name").and_then(Value::as_str),
        ) else {
            continue;
        };
        let reason = item
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("重启失败（原因未返回）")
            .to_string();
        outcomes.push((
            id.to_string(),
            name.to_string(),
            SelfCheckOutcome::Failed {
                reason,
                excerpt: Vec::new(),
            },
        ));
    }
    // 失败服务的错误摘录：最多展开 SELF_CHECK_MAX_EXCERPTS 个（每轮成本有上限）
    let mut excerpt_budget = SELF_CHECK_MAX_EXCERPTS;
    for (id, _, outcome) in outcomes.iter_mut() {
        if let SelfCheckOutcome::Failed { excerpt, .. } = outcome {
            if excerpt_budget > 0 {
                *excerpt = failure_excerpt(app, id).await;
                excerpt_budget -= 1;
            }
        }
    }
    SelfCheckReport {
        checked_at: chrono::Local::now().format("%m-%d %H:%M:%S").to_string(),
        outcomes,
        skipped: list("skipped").len(),
    }
}

pub(super) async fn ai_edited_handler(
    axum::extract::State((app, project, self_check)): axum::extract::State<(
        tauri::AppHandle,
        Option<BoundProject>,
        SelfCheckSlot,
    )>,
    axum::Json(payload): axum::Json<AiEditedPayload>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(project) = project else {
        return (
            axum::http::StatusCode::CONFLICT,
            axum::Json(json!({ "ok": false, "error": "当前 AI 会话没有绑定项目" })),
        )
            .into_response();
    };
    let source = payload.source.unwrap_or_else(|| "dsh-turn".to_string());
    log::info!(
        "[mcp] 回合结束收到 {} 个改动文件（{}）",
        payload.changed_files.len(),
        source
    );
    // 立即 202，重启在后台跑：插件是 fire-and-forget，不能被"停服务+启动"的耗时
    // 拖住；客户端即使断开，后台任务也不会被 axum 取消掉。
    let files = payload.changed_files;
    let source_for_task = source.clone();
    tauri::async_runtime::spawn(async move {
        let started_at = chrono::Utc::now();
        match restart_services_for_changed_files(&app, &project, &files, &source_for_task).await {
            Ok(value) => {
                log::info!(
                    "[mcp] 回合结束重启结果: restarted={} skipped={} failed={}",
                    value.get("restarted").and_then(Value::as_array).map_or(0, |a| a.len()),
                    value.get("skipped").and_then(Value::as_array).map_or(0, |a| a.len()),
                    value.get("failed").and_then(Value::as_array).map_or(0, |a| a.len()),
                );
                // 重启只是"发起"：再等服务落定，把"重启了"变成"验证过"。
                // 结果同时写进下一轮注入摘要与界面提示。
                let report = build_self_check_report(&app, &project, &value, started_at).await;
                let summary = format_self_check(&report);
                if !summary.is_empty() {
                    log::info!(
                        "[mcp] 回合结束自检: services={} failed={} skipped={}",
                        report.outcomes.len(),
                        report
                            .outcomes
                            .iter()
                            .filter(|(_, _, o)| matches!(o, SelfCheckOutcome::Failed { .. }))
                            .count(),
                        report.skipped,
                    );
                    if let Ok(mut slot) = self_check.lock() {
                        *slot = Some(summary);
                    }
                    emit_self_check(&app, &report);
                }
            }
            Err(e) => log::warn!("[mcp] 回合结束自动重启失败: {}", e),
        }
    });
    (
        axum::http::StatusCode::ACCEPTED,
        axum::Json(json!({ "ok": true, "accepted": true })),
    )
        .into_response()
}
