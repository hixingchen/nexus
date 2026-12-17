//! 本地服务的崩溃自动重启监督线程（决策走 `core::restart_policy`，重启走 `ProcessManager::auto_restart`）。
//! 从 commands/process.rs 拆出。
use super::*;

// ─── 崩溃自动重启（本地服务）──────────────────────────────────
//
// 与文件监听自动重启（前端 autoRestart.ts）分工：文件变更归前端（它知道"代码还在变"），
// 进程自己死了归这里。规则与预算在 core::restart_policy（开机启动器共用同一份）。

/// 启动崩溃自动重启监督线程。
///
/// 为什么必须在后端：界面最小化/隐藏时 WebView2 会节流 setInterval（≥1 分钟），
/// 崩溃判定与自动拉起不能依赖前端轮询。这个线程只做决策，真正重启走
/// `ProcessManager::auto_restart`（生命周期锁内复核失败记录）。
pub(crate) fn spawn_auto_restart_thread(app: tauri::AppHandle) {
    std::thread::Builder::new()
        .name("nexus-auto-restart".into())
        .spawn(move || {
            let mut supervisor = crate::core::auto_restart::AutoRestartSupervisor::new();
            // 已通知过的失败指纹（service_id → 失败时间戳）：同一条失败只弹一次系统通知。
            // 放在线程里而不是 `core`：core 不认识 Tauri/系统通知。
            let mut notified_failures: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut primed = false;
            let mut ticks: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_millis(1000));
                // 应用正在退出：不得再拉起新进程（stop_all 刚刚清空进程表）
                if crate::commands::app::exit_in_progress() {
                    break;
                }
                let Some(state) = app.try_state::<AppState>() else { break };
                auto_restart_tick(
                    &app, &state, &mut supervisor, &mut notified_failures, &mut primed, ticks,
                );
                ticks = ticks.wrapping_add(1);
            }
        })
        .map(|_| log::info!("[nexus] 崩溃自动重启监督线程已启动"))
        .unwrap_or_else(|e| {
            // 起不来时服务仍能手动启停，只是崩溃后停在失败态——必须留痕
            log::warn!("[nexus] 崩溃自动重启监督线程启动失败（崩溃服务将只停留在失败态）: {}", e);
        });
}

/// 这次失败是否值得发系统通知（纯函数，单测覆盖）。
///
/// 只在**最终失败**时通知，避免崩溃循环里每次重启都弹一条：
/// - 开机启动服务的失败记录是最终态（runner 自动重启期间 phase 是 `restarting`）；
/// - 本地服务只有关闭了崩溃自动重启时才是最终态；开着的话，重试用尽由
///   `service-auto-restart` 事件负责。
pub(super) fn should_notify_failure(f: &crate::core::process::FailedService) -> bool {
    f.source == "boot" || !f.crash_restart
}

/// 新失败 → 系统通知（窗口不在前台时才真的发；前台由应用内失败卡片承担）。
///
/// 只通知**最终失败**：
/// - 开机启动服务进了失败表就是最终态（runner 自动重启期间 phase 是 `restarting`）；
/// - 本地服务只在关闭了崩溃自动重启时才是最终态；开着的话，重试用尽由
///   `service-auto-restart` 事件负责。
///
/// `notified_failures` 按 `(service_id, timestamp)` 去重：同一失败在后续轮询里补齐
/// 端口冲突等字段不会重复弹。第一拍只做种子、不通知——应用启动时已存在的失败
/// （例如开机服务上次就失败了）在界面上能看到，不该每次启动都弹一遍。
pub(super) fn notify_new_failures(
    app: &tauri::AppHandle,
    failed: &[crate::core::process::FailedService],
    notified_failures: &mut std::collections::HashMap<String, String>,
    primed: &mut bool,
) {
    let first_snapshot = !*primed;
    for f in failed {
        if notified_failures.get(&f.service_id).map(|t| t == &f.timestamp).unwrap_or(false) {
            continue;
        }
        notified_failures.insert(f.service_id.clone(), f.timestamp.clone());
        if first_snapshot {
            continue;
        }
        if !should_notify_failure(f) {
            continue;
        }
        let name = if f.service_name.is_empty() { &f.service_id } else { &f.service_name };
        let code = f.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".into());
        let title = format!("服务「{}」运行失败", name);
        let body = format!("退出码 {}；失败输出已保留在应用内的日志面板。", code);
        if let Err(e) = crate::commands::notify::notify_if_background(app, "error", &title, &body) {
            log::warn!("[nexus] 发送失败系统通知失败（{}）: {}", name, e);
        }
    }
    *primed = true;
}

pub(super) fn auto_restart_tick(
    app: &tauri::AppHandle,
    state: &AppState,
    supervisor: &mut crate::core::auto_restart::AutoRestartSupervisor,
    notified_failures: &mut std::collections::HashMap<String, String>,
    primed: &mut bool,
    ticks: u64,
) {
    // 退出流程已开始：stop_all 正在清场，绝不能再拉起新进程
    if crate::commands::app::exit_in_progress() {
        return;
    }
    // 第一拍先 tick：把启动时已存在的失败捞出来做"已通知"种子，避免历史失败在启动后
    // 被当成新失败弹一遍。之后仅在生命周期心跳线程创建失败时兜底 tick（会留 warn）。
    if !*primed
        || !crate::core::process::LIFECYCLE_TICKER_ALIVE
            .load(std::sync::atomic::Ordering::Relaxed)
    {
        state.process_mgr.tick();
    }
    let mut failed = state.process_mgr.failed();
    // 开机启动服务的失败也在这里统一发通知：它的 state.json 只有 get_running
    // （前端轮询，隐藏时会节流）会读。每 3 拍读一次，代价与前端 3 秒轮询同量级。
    if ticks.is_multiple_of(3) {
        failed.extend(crate::commands::boot::boot_failed_services());
    }
    notify_new_failures(app, &failed, notified_failures, primed);
    // 运行表只取 (id, 启动时刻)：监督器用它判断服务是否已重新跑起来
    let running: Vec<(String, u64)> = state
        .process_mgr
        .snapshot_running_detail()
        .into_iter()
        .map(|d| (d.service_id, d.started_at))
        .collect();
    let actions = supervisor.poll(
        &failed,
        &running,
        crate::core::restart_policy::now_millis(),
    );
    for action in actions {
        match action {
            crate::core::auto_restart::AutoRestartAction::Restart(plan) => {
                execute_auto_restart(app, state, plan)
            }
            crate::core::auto_restart::AutoRestartAction::GiveUp(plan) => {
                report_auto_restart_give_up(app, state, plan)
            }
        }
    }
}

pub(super) fn execute_auto_restart(
    app: &tauri::AppHandle,
    state: &AppState,
    plan: crate::core::auto_restart::RestartPlan,
) {
    let service_id = plan.service_id;
    let info = match get_service_info(&state.db, &service_id) {
        Ok(info) => info,
        Err(e) => {
            // 服务被删/库损坏：没有可启动的配置，留在失败态即可
            log::warn!("[nexus] 自动重启 {} 跳过：{}", service_id, e);
            return;
        }
    };
    // 开机启动器才是它的所有者：本地监督器拉起会出现第二份实例。
    // （服务配置为 boot_enabled 但历史上在本地跑过时，也可能走到这里。）
    if info.boot_enabled || crate::commands::boot::live_boot_service(&service_id).is_some() {
        log::info!(
            "[nexus] 自动重启 {} 跳过：服务由开机启动器管理（本地不重复拉起）",
            service_id
        );
        return;
    }
    // 排期之后用户又关掉了开关：失败记录里存的是当时的值，必须在执行前再查一次库。
    // （正在运行的实例由 update_service 即时同步；这里兜住"已失败、无进程表项"的情况。）
    if !info.crash_restart {
        log::info!("[nexus] 自动重启 {} 跳过：服务已关闭崩溃自动重启", service_id);
        return;
    }
    let envs = match crate::core::process::parse_env_vars(&info.env_vars) {
        Ok(envs) => envs,
        Err(e) => {
            log::warn!("[nexus] 自动重启 {} 跳过：环境变量解析失败: {}", service_id, e);
            state
                .process_mgr
                .append_system_line(&service_id, format!("自动重启失败：{}", e));
            emit_auto_restart_notice(app, &service_id, &info.name, "failed", plan.attempt, &e);
            return;
        }
    };
    let uptime_secs = plan.uptime_ms.unwrap_or(0) / 1000;
    let code = plan.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".into());
    let note = format!(
        "自动重启（第 {} 次）：上次运行意外退出（退出码: {}，运行 {} 秒）；崩溃日志保留在下方",
        plan.attempt, code, uptime_secs
    );
    log::info!(
        "[nexus] 自动重启服务 {} ({})：第 {}/{} 次，上次退出码={:?}，运行 {:?}ms",
        service_id, info.name, plan.attempt,
        crate::core::restart_policy::MAX_RESTARTS, plan.exit_code, plan.uptime_ms
    );
    let started = state.process_mgr.auto_restart(
        crate::core::process::ServiceSpawn {
            project_id: &info.project_id,
            service_id: &service_id,
            name: &info.name,
            command: &info.command,
            cwd: &info.cwd,
            env_vars: &envs,
            log_sink: log_sink(app),
            health_check: parse_health(&info.health_check),
            crash_restart: info.crash_restart,
        },
        &plan.failure_timestamp,
        note,
    );
    match started {
        Ok(true) => {}
        Ok(false) => log::info!(
            "[nexus] 自动重启 {} 跳过：失败记录已被用户/文件监听抢先处理",
            service_id
        ),
        Err(e) => {
            // 两种失败形态：spawn 失败会由 start 写回一条新的失败记录（运行时长不可知 →
            // 不会再次进入崩溃重启）；工作目录为空等早退则不会。统一补一条，保证卡片上
            // 看得见"失败"，而不是服务凭空消失、只剩一条日志。
            log::warn!("[nexus] 自动重启服务 {} 失败: {}", service_id, e);
            state.process_mgr.record_auto_restart_failure(&service_id, &info.name);
            state
                .process_mgr
                .append_system_line(&service_id, format!("自动重启失败：{}", e));
            emit_auto_restart_notice(app, &service_id, &info.name, "failed", plan.attempt, &e);
            let title = format!("服务「{}」自动重启失败", info.name);
            if let Err(ne) = crate::commands::notify::notify_if_background(app, "error", &title, &e) {
                log::warn!("[nexus] 发送自动重启失败通知失败: {}", ne);
            }
        }
    }
}

pub(super) fn report_auto_restart_give_up(
    app: &tauri::AppHandle,
    state: &AppState,
    plan: crate::core::auto_restart::GiveUpPlan,
) {
    let name = get_service_info(&state.db, &plan.service_id)
        .map(|info| info.name)
        .unwrap_or_else(|_| plan.service_id.clone());
    let note = format!(
        "自动重启已用尽（{} 分钟内 {} 次），不再自动重启；日志保留下方，请检查后手动处理",
        crate::core::restart_policy::WINDOW_MS / 60_000,
        plan.attempts
    );
    state.process_mgr.append_system_line(&plan.service_id, note.clone());
    log::warn!("[nexus] 服务 {} {}", plan.service_id, note);
    emit_auto_restart_notice(app, &plan.service_id, &name, "gave_up", plan.attempts, &note);
    // 通知由后端发：窗口隐藏时前端事件监听虽然通常还在，但 WebView 被节流/挂起时
    // 不该让"重试用尽"这种关键事件跟着丢。
    let title = format!("服务「{}」自动重启已停止", name);
    if let Err(e) = crate::commands::notify::notify_if_background(app, "error", &title, &note) {
        log::warn!("[nexus] 发送自动重启停止通知失败: {}", e);
    }
}

/// 自动重启相关事件：前端只在"用尽/启动失败"时提示用户，成功的重启是静默的
/// （崩溃循环里每次弹一条会淹没界面）。
#[derive(Clone, serde::Serialize)]
pub(crate) struct AutoRestartNotice {
    pub(crate) service_id: String,
    pub(crate) service_name: String,
    /// gave_up = 预算用尽；failed = 这次自动重启本身没成功
    pub(crate) status: &'static str,
    pub(crate) attempts: u32,
    pub(crate) error: String,
}

pub(super) fn emit_auto_restart_notice(
    app: &tauri::AppHandle,
    service_id: &str,
    service_name: &str,
    status: &'static str,
    attempts: u32,
    error: &str,
) {
    if let Err(e) = app.emit(
        "service-auto-restart",
        AutoRestartNotice {
            service_id: service_id.to_string(),
            service_name: service_name.to_string(),
            status,
            attempts,
            error: error.to_string(),
        },
    ) {
        log::warn!(
            "[nexus] 自动重启事件发送失败（前端可能尚未注册监听）: {}",
            e
        );
    }
}
