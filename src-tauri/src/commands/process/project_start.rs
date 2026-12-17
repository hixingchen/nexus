//! 项目批量启动 / 停止：端口预检、并发批次、就绪等待与取消代际（`ProjectStartControl`）。
//! 从 commands/process.rs 拆出。
use super::*;

// 批量启动的行结构已迁到 database::services（仓储层）；这里沿用原名。
use crate::database::services::ProjectStartRow;

/// 批量启动时，本服务启动后是否要等它就绪再启动下一个。
///
/// 两个条件缺一不可：配置了就绪检查（None 没有可等的目标），且未关闭阻断开关。
/// 关闭阻断只影响「全部启动」的先后节奏；运行态判定与自动重启探测仍使用同一份检查。
pub(super) fn waits_for_readiness(check: &crate::core::health::HealthCheck, health_required: bool) -> bool {
    health_required && !matches!(check, crate::core::health::HealthCheck::None)
}

/// 就绪检查等待：只对**配置了检查**的服务生效（None 立即返回，不改变原有启动语义）。
///
/// 等待在上限内轮询；进程提前退出立即失败，超时带上检查描述（TCP/日志关键字），
/// 让"卡在哪一项"能在启动结果里直接看到。
pub(super) fn wait_for_health(
    state: &AppState,
    project_id: &str,
    run: u64,
    service_id: &str,
    check: &crate::core::health::HealthCheck,
) -> Result<(), String> {
    use crate::core::health::HealthCheck;
    let Some(timeout) = crate::core::health::timeout(check) else { return Ok(()) };
    let started = std::time::Instant::now();
    loop {
        // 用户已点停止：结束本轮等待（进程由 stop_project_services 负责结束），
        // 外层循环随后也会因取消而退出——不把"被停止"记成启动失败
        if !state.project_start.can_continue(project_id, run) {
            return Ok(());
        }
        if !state.process_mgr.is_running(service_id) {
            // 停止与进程退出存在毫秒级交错：再确认一次不是"用户停止导致"的退出
            if !state.project_start.can_continue(project_id, run) {
                return Ok(());
            }
            return Err("进程在就绪前退出".into());
        }
        let ready = match check {
            HealthCheck::None => true,
            HealthCheck::Delay { .. } => started.elapsed() >= timeout,
            HealthCheck::Tcp { host, port, .. } => crate::core::health::tcp_ready_with_timeout(
                host, *port, Duration::from_millis(500),
            ),
            HealthCheck::LogContains { pattern, .. } => {
                // 与 get_running 同口径：只认本次运行的日志缓冲（含跟随文件的新增行），
                // 不读文件里的历史内容，避免上一次运行的关键字让本次"秒就绪"
                state.process_mgr.logs_contain(service_id, pattern)
            }
        };
        if ready {
            // 与 get_running 共用同一份缓存：启动等待已经确认就绪，不必下一拍再探测一次
            state.process_mgr.mark_health_ready(service_id);
            return Ok(());
        }
        if started.elapsed() >= timeout {
            return Err(format!(
                "就绪检查超时（{}）",
                crate::core::health::describe(check)
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// 「全部启动」的结果：逐服务失败清单 + 是否被「全部停止」取消。
///
/// `cancelled` 必须回给调用方（UI/MCP）：被取消时后续服务没有启动，停止动作
/// 已经关掉了项目级文件监听——调用方若还按"启动成功"去开监听，会留下
/// "项目已停止但仍在监听、改文件可能触发重启"的残留。
#[derive(serde::Serialize)]
pub struct StartProjectResult {
    pub errors: Vec<String>,
    pub cancelled: bool,
}

/// 一键启动项目全部已启用服务。
///
/// 异步 + spawn_blocking：本命令会**串行** spawn 每个服务，并且先调 `running()`
/// 为已退出进程收尸（taskkill + 最长 2s + 2×1s per 进程）。同步执行时这段工作
/// 内联在 IPC 请求路径上，会与所有其他 invoke（含 3 秒轮询 get_running）排队，
/// 前端点"全部启动"后整体失去响应。同族的 stop_project_services 早就隔离了。
#[tauri::command]
pub async fn start_project_services(app_handle: tauri::AppHandle, project_id: String) -> Result<StartProjectResult, String> {
    if project_id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        // 领本轮代次：并发的重复批量启动会取代上一轮（旧轮在每次 spawn 前自动退出）。
        // 停止项目会取消当前代次，本轮就此不再拉起后面的服务。
        let run = state.project_start.begin(&project_id);
        // 仓储读取（SQL 在 database::services）
        let services = state.db.project_start_rows(&project_id)?;
        let mut errors = Vec::new();
        // 已在运行的服务跳过（start 对已运行返回"已在运行中"，混在 errors 里会误报启动失败）
        let running_ids: std::collections::HashSet<String> = state.process_mgr.running()
            .into_iter().map(|(_, service_id, _)| service_id).collect();
        let boot_ids = crate::commands::boot::boot_running_ids();
        // 端口预检一轮只取一次端口表 + 进程快照：每个服务各查一次会在大项目里
        // 反复枚举整张 TCP 表（20 个服务 = 20 次全表扫描）
        let ports_by_pid = crate::core::ports::listening_ports_by_pid();
        let proc_snapshot = crate::core::winproc::snapshot_processes();
        for svc in &services {
            // 停止已落地：后面的服务一个都不再拉起（含开机启动路由/端口预检的副作用）
            if !state.project_start.can_continue(&project_id, run) { break; }
            let ProjectStartRow {
                id, name, command: cmd, cwd, env_vars, open_port, boot_enabled,
                boot_credential_mode: boot_mode, health_check: health_raw, health_required,
                crash_restart,
            } = svc;
            // 正在构建的服务跳过：构建完成后 build_and_start 会自行启动它；
            // 此刻启动等于让服务跑在未完成的产物上（与 start_service 同一个判据）
            if state.tool_cmds.peek(&format!("build:{}", id)).is_some() {
                errors.push(format!("{}: 正在构建中，已跳过（构建完成后会自动启动）", name));
                continue;
            }
            if boot_ids.contains(id) { continue; }
            // 本地已在运行：直接跳过（必须排在开机启动路由之前，否则本地实例 +
            // 开机启动配置会再起一份 boot 实例）
            if running_ids.contains(id) { continue; }
            // 开机启动服务：按**配置的模式**路由（manifest 按它生成；旧模式的残留条目不能带偏）
            if *boot_enabled {
                let configured = crate::core::boot::BootMode::parse(boot_mode)
                    .unwrap_or(crate::core::boot::BootMode::S4u);
                if crate::commands::boot::runner_reachable_now(configured) {
                    if let Err(e) = crate::commands::boot::send_service_command(configured, "start", id) {
                        errors.push(format!("{}: {}", name, e));
                    }
                    continue;
                }
                // 启动器不可达：跳过而不是落本地，否则批量启动会造出第二份进程
                errors.push(format!("{}: 配置为开机启动，但对应启动器未运行；已跳过本地启动", name));
                continue;
            }
            // 已取消开机启动，但启动器里的实例还在跑：同样不能起第二份
            if crate::commands::boot::live_boot_service(id).is_some() {
                errors.push(format!("{}: 仍由开机启动器运行；已跳过本地启动（先停止该实例）", name));
                continue;
            }
            // 端口冲突预检：批量启动不该明知端口被占用还去 spawn（失败日志更难读）。
            // 只跳过这一项并计入失败清单，其余服务照常启动。
            let candidates: Vec<u16> = if *open_port > 0 {
                vec![*open_port as u16]
            } else {
                state.process_mgr.last_ports(id)
            };
            if let Some(c) = candidates.into_iter().find_map(|port| {
                crate::core::ports::conflict_of_with(port, &ports_by_pid, &proc_snapshot)
            }) {
                let who = c.occupants.iter()
                    .map(|o| format!("{} (PID {})", o.name, o.pid))
                    .collect::<Vec<_>>()
                    .join("、");
                errors.push(format!("{}: 端口 {} 已被 {} 占用；已跳过启动", name, c.port, who));
                continue;
            }
            // 环境变量非法同样计入本次批量启动的失败列表（原实现解析失败会静默忽略该服务）
            let envs = match crate::core::process::parse_env_vars(env_vars) {
                Ok(v) => v,
                Err(e) => { errors.push(format!("{}: {}", name, e)); continue; }
            };
            let health = parse_health(health_raw);
            // 判定与 spawn 同锁：停止若发生在这一刻前后，要么它看到这个进程并杀掉，
            // 要么这里看到取消标记而不 spawn——不会留下"停止之后才起来"的服务
            let started = match state.project_start.if_active(&project_id, run, || {
                state.process_mgr.start(crate::core::process::ServiceSpawn {
                    project_id: &project_id, service_id: id, name, command: cmd, cwd,
                    env_vars: &envs, log_sink: log_sink(&app_handle), health_check: health.clone(),
                    crash_restart: *crash_restart,
                })
            }) {
                Some(r) => r,
                None => break,
            };
            match started {
                Ok(()) => {
                    // 配置了就绪检查且未关闭阻断才等待；这是“依赖等待”的落点：
                    // 前一个服务没就绪，后面的服务不启动。超时/早退只记入本次启动结果，不杀进程。
                    // health_required=false（前后端并行）：直接启动下一个，检查仍在后台
                    // 计算 ready/unready 供界面与自动重启探测使用。
                    if waits_for_readiness(&health, *health_required) {
                        if let Err(e) = wait_for_health(&state, &project_id, run, id, &health) {
                            errors.push(format!("{}: {}", name, e));
                        }
                    }
                }
                Err(e) => errors.push(format!("{}: {}", name, e)),
            }
        }
        // 结束前取取消状态：取消可能发生在最后一个服务的等待期间（循环已正常走完），
        // 此时同样不能再让调用方去开文件监听
        let cancelled = !state.project_start.can_continue(&project_id, run);
        state.project_start.finish(&project_id, run);
        Ok(StartProjectResult { errors, cancelled })
    }).await.map_err(|e| format!("启动项目服务任务失败: {}", e))?
}

/// 停止项目全部服务（每服务清理最长数秒 × N → 异步执行避免阻塞 IPC）
#[tauri::command]
pub async fn stop_project_services(app: tauri::AppHandle, project_id: String) -> Result<Vec<String>, String> {
    if project_id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // **先取消**正在进行的批量启动，再停进程：启动循环每次 spawn 前都会检查取消标记，
        // 并发的 spawn 与 cancel 在同一把锁内判定——停止返回后不会再有新服务被拉起。
        state.project_start.cancel(&project_id);
        // 进程 key 为 service_id，需查出项目下所有服务 id 逐个停止（仓储读取）
        let ids: Vec<String> = state.db.service_ids_for_project(&project_id)?;
        // runner 拥有的服务交给**拥有它的模式**的 runner 停；只有本地服务走 ProcessManager。
        // 两边的 id 互斥（所有权唯一），因此可以安全地拆开处理。
        let mut errors: Vec<String> = Vec::new();
        let mut local_ids: Vec<String> = Vec::new();
        for id in ids {
            // 启动器可达走命令队列；失联时按 state 里的 PID 兜底结束（同一套口径）。
            // 每个 id 都再过一遍本地清理：历史上双开过时两边都要停，表里没有就是 no-op。
            if let Err(e) = crate::commands::boot::stop_boot_service(&id) {
                errors.push(format!("{}: {}", id, e));
            }
            local_ids.push(id);
        }
        // 停止全部：**一轮只取一次进程快照 + 并行停止**（PERF-21 / PERF-20①）。
        //
        // 串行版本的墙钟最坏是 5s × 服务数（单服务收尸尾段：2s 等子进程 + 三个 1s 等 reader），
        // 18 个服务 ≈ 90s，而这期间界面没有任何进度反馈。各服务的清理互不依赖（各自持自己的
        // 生命周期锁，进程表只在摘表时短暂加锁），可以并行；快照取在**杀任何东西之前**，
        // 后代与父进程的链按原始快照判定，也顺带把"每服务各枚举一次全系统进程表"降成一次。
        //
        // 错误照旧**逐个收集**（原实现 `let _ = stop(id)` 丢弃错误，命令恒返回成功，
        // 用户看到"已停止"而进程还在跑）。
        let snapshot = crate::core::winproc::snapshot_processes();
        errors.extend(std::thread::scope(|scope| {
            let handles: Vec<_> = local_ids
                .iter()
                .map(|id| {
                    let mgr = &state.process_mgr;
                    let snap: &[crate::core::winproc::ProcEntry] = &snapshot;
                    scope.spawn(move || {
                        mgr.stop_with_snapshot(id, Some(snap))
                            .err()
                            .map(|e| format!("{}: {}", id, e))
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok().flatten()).collect::<Vec<_>>()
        }));
        for e in &errors {
            log::warn!("[nexus] 停止服务失败: {}", e);
        }
        // 停止项目级文件监听（项目停止 = 总开关，所有服务监听一并关闭）
        if let Err(e) = state.file_watcher.stop_watching(&project_id) {
            log::warn!("[nexus] 停止项目文件监听失败: {}", e);
            errors.push(format!("文件监听: {}", e));
        }
        Ok(errors)
    }).await.map_err(|e| format!("停止项目服务任务失败: {}", e))?
}
