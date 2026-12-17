use std::collections::VecDeque;
use std::time::Duration;
use tauri::{Emitter, Manager, State};
use serde::Serialize;
use crate::AppState;
use crate::core::health::HealthCheck;
use crate::core::process::LogLine;
use std::sync::Arc;


// ── 子模块（审计 ARCH：process.rs 原 3150 行，按职责拆出） ──
mod auto_restart;
mod port_actions;
mod project_start;
mod tool_command;

pub(crate) use auto_restart::*;
pub use port_actions::*;
pub use project_start::*;
pub use tool_command::*;


/// 启动/重启服务所需的配置（收成结构体，避免 7 元组串位与 clippy 的 type_complexity）。
struct ServiceInfo {
    name: String,
    command: String,
    cwd: String,
    project_id: String,
    env_vars: String,
    boot_enabled: bool,
    boot_credential_mode: String,
    health_check: String,
    crash_restart: bool,
    /// 重启前构建命令（空串 = 不构建）
    build_command: String,
    /// 构建超时（秒）：0 = 不限制
    build_timeout_secs: i64,
}

/// 解析服务配置里的就绪检查；非法值不阻断启动（按"进程存活即就绪"处理并留痕）。
fn parse_health(raw: &str) -> crate::core::health::HealthCheck {
    match crate::core::health::parse(raw) {
        Ok(check) => check,
        Err(e) => {
            log::warn!("[nexus] 服务就绪检查解析失败（按进程存活处理）: {}", e);
            crate::core::health::HealthCheck::None
        }
    }
}

fn get_service_info(
    db: &crate::database::Database,
    service_id: &str,
) -> Result<ServiceInfo, String> {
    // 仓储读取（SQL 在 database::services）
    let row = db.runtime_service_row(service_id)?;
    Ok(ServiceInfo {
        name: row.name,
        command: row.command,
        cwd: row.cwd,
        project_id: row.project_id,
        env_vars: row.env_vars,
        boot_enabled: row.boot_enabled,
        boot_credential_mode: row.boot_credential_mode,
        health_check: row.health_check,
        crash_restart: row.crash_restart,
        build_command: row.build_command,
        build_timeout_secs: row.build_timeout_secs,
    })
}


/// 运行中服务（含所属项目，供前端按项目维度判断运行状态）
#[derive(Serialize)]
pub struct RunningService {
    pub service_id: String,
    pub project_id: String,
    /// 正在跟随的日志文件（None = 没在跟随）
    ///
    /// 跟着运行状态一起返回，前端就能在已有的 3 秒轮询里拿到"在跟哪个文件"，
    /// 不必为它单独开一条查询：菜单据此显示「取消跟随日志文件」并标出文件名。
    pub followed_log: Option<String>,
    /// 进程来源：local（Nexus 自己拉起） / boot（开机启动器）
    pub source: String,
    /// 就绪阶段：starting（等待检查） / ready（检查通过） / unready（检查超时，进程仍在跑）
    pub phase: String,
    /// 配置了就绪检查时的说明（如 `TCP 127.0.0.1:3306`）；None = 未配置
    pub health_note: Option<String>,
    /// 自动发现的监听端口（去重升序；一个服务可能有多个）
    pub listening_ports: Vec<u16>,
}

/// 「启动中」宽限期：无健康检查配置时，进程存活超过这个时长即视为 ready。
///
/// 目的只是区分"刚 spawn、端口还没起来"与"已经跑了一会儿"，不是真正的就绪判定
/// （真正的检查在 Phase B；超时也不会标失败）。
const READY_GRACE_MS: u64 = 1_000;


/// 运行状态总览：运行中 + 意外失败（前端分别渲染运行态与失败态）
#[derive(Serialize)]
pub struct ProcessStatus {
    pub running: Vec<RunningService>,
    pub failed: Vec<crate::core::process::FailedService>,
}

/// 删除服务/项目的结果。
///
/// 删除本身成功，但停止进程可能失败（安全软件拦截、启动器失联、外部进程不受管等）。
/// 不能再用 `void` 把失败吞掉：数据库记录已经删了，界面是用户唯一的知情人。
#[derive(Debug, Clone, Serialize)]
pub struct DeleteResult {
    /// 停止失败的项（空 = 进程都已停下）；前端据此提示“已删除，但进程未停止”
    pub stop_warnings: Vec<String>,
}

// ─── Tauri Commands ───────────────────────────────────────────

/// 启动路由：本地进程 / 开机启动器 / 两者冲突时该拒绝哪一边。
///
/// 抽成纯函数是为了把最容易回归的“所有权判定”变成真值表测试：同一份逻辑原先散落在
/// 多层 if 里，改一处分支就可能让“本地 + runner 双开”或“明明在跑却再起一份”回归。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartRoute {
    AlreadyLocal,
    BootAlreadyLive,
    BootStart,
    BootUnreachableLive,
    BootUnreachable,
    LocalBlockedByLiveBoot,
    Local,
}

fn decide_start_route(
    local_running: bool,
    boot_active: bool,
    runner_reachable: bool,
    live_boot: bool,
) -> StartRoute {
    if local_running {
        return StartRoute::AlreadyLocal;
    }
    if boot_active {
        return match (runner_reachable, live_boot) {
            (true, true) => StartRoute::BootAlreadyLive,
            (true, false) => StartRoute::BootStart,
            (false, true) => StartRoute::BootUnreachableLive,
            (false, false) => StartRoute::BootUnreachable,
        };
    }
    if live_boot { StartRoute::LocalBlockedByLiveBoot } else { StartRoute::Local }
}

/// 启动单个服务。
///
/// 异步 + spawn_blocking：spawn 进程、绑定 Job Object、建 2 个 reader 线程都是阻塞操作，
/// 且 `start()` 的 TOCTOU 分支可能进入 `cleanup_process`（taskkill + 最长 2s + 2×1s）。
/// 同族的 stop/restart/get_running 早已隔离，只有"启动"这一侧此前遗漏。
#[tauri::command]
pub async fn start_service(app_handle: tauri::AppHandle, service_id: String) -> Result<(), String> {
    // 构建占位存在 = 该服务正在构建：此时启动会让它跑在未完成的产物上。
    // build_and_start / restart 在构建完成时会自行启动（走 start_service_inner，不经过这里），
    // 这里只拦"构建期间从其他入口（全部启动、MCP 等）绕过构建"的启动。
    {
        let state = app_handle.state::<AppState>();
        if state.tool_cmds.peek(&format!("build:{}", service_id)).is_some() {
            return Err("服务正在构建中，构建完成后会自动启动；请等待构建结束".into());
        }
    }
    start_service_inner(app_handle, service_id, false).await
}

/// 启动的执行段。`preserve_logs=true` 时保留日志缓冲——重启流程里构建输出已经写进去，
/// 清掉会让用户看不到构建过程。
async fn start_service_inner(
    app_handle: tauri::AppHandle,
    service_id: String,
    preserve_logs: bool,
) -> Result<(), String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        let info = get_service_info(&state.db, &service_id)?;
        // 先推进一拍（崩溃/秒退的服务可能还没从表里摘掉）
        state.process_mgr.tick();
        let configured = crate::core::boot::BootMode::parse(&info.boot_credential_mode)
            .unwrap_or(crate::core::boot::BootMode::S4u);
        // manifest 只收 `boot_enabled=1`（「跟随项目启动」是独立范围，不再影响开机）。
        // 未配置开机启动时启动器不负责它，此时不能把 start 发给 runner。
        let boot_active = info.boot_enabled;
        let live = crate::commands::boot::live_boot_service(&service_id);
        let route = decide_start_route(
            state.process_mgr.is_running(&service_id),
            boot_active,
            // 启动按**配置的模式**路由：manifest 是按它生成的，不能被旧模式里的残留条目带偏
            boot_active && crate::commands::boot::runner_reachable_now(configured),
            live.is_some(),
        );
        match route {
            StartRoute::AlreadyLocal => return Err(format!("服务「{}」已在本地运行中", info.name)),
            StartRoute::BootAlreadyLive => {
                let pid = live.as_ref().and_then(|(_, st)| st.pid).unwrap_or(0);
                return Err(format!(
                    "服务「{}」已在开机启动器中运行（PID {}）；需要重启请点「重启」，停止请点「停止」。",
                    info.name, pid
                ));
            }
            StartRoute::BootStart => {
                return crate::commands::boot::send_service_command(configured, "start", &service_id)
                    .map_err(|e| format!("服务「{}」{}", info.name, e));
            }
            StartRoute::BootUnreachableLive => {
                let (source, pid) = live.as_ref()
                    .map(|(source, st)| (*source, st.pid.unwrap_or(0)))
                    .unwrap_or(("", 0));
                return Err(format!(
                    "服务「{}」正在由{}启动器运行（PID {}），但启动器当前不可达；已阻止本地重复启动。可在「设置 > 服务开机启动」强制停止，或重新启动启动器。",
                    info.name,
                    if source == "legacy" { "旧版" } else { "开机" },
                    pid
                ));
            }
            StartRoute::BootUnreachable => {
                return Err(format!(
                    "服务「{}」配置为开机启动，但对应启动器未运行；已阻止本地重复启动。请到「设置 > 服务开机启动」启动/修复启动器，或先关闭该服务的开机启动再本地运行。",
                    info.name
                ));
            }
            StartRoute::LocalBlockedByLiveBoot => {
                let pid = live.as_ref().and_then(|(_, st)| st.pid).unwrap_or(0);
                return Err(format!(
                    "服务「{}」仍由开机启动器运行（PID {}）；已阻止本地重复启动。请先点服务卡片上的「停止」，停止后即可本地启动。",
                    info.name, pid
                ));
            }
            StartRoute::Local => {}
        }
        let envs = crate::core::process::parse_env_vars(&info.env_vars)?;
        let health_check = parse_health(&info.health_check);
        let spec = crate::core::process::ServiceSpawn {
            project_id: &info.project_id, service_id: &service_id, name: &info.name,
            command: &info.command, cwd: &info.cwd, env_vars: &envs, log_sink: log_sink(&app_handle),
            health_check, crash_restart: info.crash_restart,
        };
        (if preserve_logs {
            state.process_mgr.start_preserving_logs(spec)
        } else {
            state.process_mgr.start(spec)
        }).map_err(|e| format!("服务「{}」{}", info.name, e))
    }).await.map_err(|e| format!("启动服务任务失败: {}", e))?
}

/// 停止服务（清理含 taskkill + 等待 reader 线程，最长数秒 → 异步执行避免阻塞 IPC）
#[tauri::command]
pub async fn stop_service(app: tauri::AppHandle, service_id: String) -> Result<(), String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // runner 可达 → 走命令队列；启动器失联但子进程还活着 → 按 PID 兜底结束，
        // 不让“启动器没响应”变成“这个服务再也停不掉”。
        // 本地进程表也收一次（历史上本地/开机启动双开过时，两边都要停）。
        // 分阶段留痕：停止卡住时，nexus.log 里能直接看出卡在开机启动器还是本地收尸，
        // 而不是只看到前端那条“超过 25 秒未返回”。
        let started = std::time::Instant::now();
        // 构建进行中：停止 = 取消构建。先推进停止代际**再**终止构建进程树——
        // 构建被杀后 build_and_start 可能先于本地停止阶段返回，代际没变的话它会
        // 把"被终止的构建"当普通构建失败报出来（带长输出尾部的错误弹窗）。
        // 代际变化后它一律返回"已取消构建与启动"（见 build_and_start_service 的检查）。
        let build_run_id = format!("build:{}", service_id);
        if state.tool_cmds.peek(&build_run_id).is_some() {
            state.process_mgr.note_explicit_stop(&service_id);
            match stop_tool_command_inner(&state.tool_cmds, &build_run_id) {
                Ok(()) => log::info!("[nexus] stop_service {}: 已终止进行中的构建", service_id),
                // 刚占位未 spawn（pid=0）时杀不掉：窗口极小，构建跑完也不会启动服务
                Err(e) => log::warn!(
                    "[nexus] stop_service {}: 终止构建失败（{}），构建可能仍会跑完，但不会再自动启动服务",
                    service_id, e
                ),
            }
        }
        let boot_result = crate::commands::boot::stop_boot_service(&service_id);
        log::info!(
            "[nexus] stop_service {}: 开机启动器阶段完成 ({:?})，结果={:?}",
            service_id, started.elapsed(), boot_result
        );
        // **两段都要尝试**：启动器失败（不可达/超时）时，本地可能还残留同一服务的实例
        // （历史上双开过）。原写法 `boot_result?` 会直接跳过后面的本地停止，与上面
        // “两边都要停”的注释相反，用户看到的就是“点了停止，进程还在”。
        let local_result = state.process_mgr.stop(&service_id);
        log::info!(
            "[nexus] stop_service {}: 本地进程阶段完成 ({:?})，结果={:?}",
            service_id, started.elapsed(), local_result
        );
        match (boot_result, local_result) {
            (Err(boot), Err(local)) => Err(format!("{}；{}", boot, local)),
            (Err(boot), Ok(())) => Err(boot),
            (Ok(_), local) => local,
        }
    }).await.map_err(|e| format!("停止服务任务失败: {}", e))?
}

/// 取消跟随日志文件（服务本身不受影响）。
///
/// 返回被取消的文件路径：前端要能区分"确实取消了一个跟随"与"本来就没在跟随"，
/// 否则用户点了一下没有任何反馈，不知道是成功了还是没生效。
#[tauri::command]
pub async fn unfollow_service_log(app: tauri::AppHandle, service_id: String) -> Result<Option<String>, String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        Ok(state.process_mgr.unfollow_log(&service_id))
    }).await.map_err(|e| format!("取消跟随任务失败: {}", e))?
}

/// 构建输出是否写进该服务的**本地**日志缓冲。
///
/// 开机启动器的服务日志来自 runner 的日志文件（`get_service_logs` 本地为空才回落到文件）；
/// 往本地缓冲写构建输出会让日志面板只显示构建行、把 runner 日志挡掉。这类服务只把
/// 构建输出留给失败原因（随错误返回），不写本地缓冲。
fn build_logs_to_service_log(info: &ServiceInfo) -> bool {
    !info.boot_enabled
}

/// 失败时带回的输出尾部：太多行的编译错误在弹窗/工具返回里读不完。
fn build_output_tail(output: &str) -> String {
    const MAX_LINES: usize = 40;
    const MAX_CHARS: usize = 4000;
    let total_lines = output.lines().count();
    let mut lines: Vec<&str> = output.lines().rev().take(MAX_LINES).collect();
    lines.reverse();
    let mut tail = lines.join("\n");
    let chars: Vec<char> = tail.chars().collect();
    if chars.len() > MAX_CHARS {
        tail = chars[chars.len() - MAX_CHARS..].iter().collect();
    }
    if total_lines > MAX_LINES { format!("…（省略前 {} 行）\n{}", total_lines - MAX_LINES, tail) } else { tail }
}

/// 构建进程的执行结果（`run_build_process` 的返回值）
struct BuildProcessResult {
    success: bool,
    timed_out: bool,
    exit_code: Option<i32>,
    output: String,
}

/// 执行构建进程并收集输出（**不依赖 AppHandle，可单测**）。
///
/// `on_spawn` 在进程创建后立即收到 pid：调用方据此把 pid 登记进运行表，「停止」才能
/// 结束这条构建（见 `set_pid_by_run_id`）。`on_batch` 收到按 50ms 合帧 / 64KB 切批后的
/// 输出批次（与工具命令输出同一套机制）。
/// 超时会终止整棵进程树；返回结果由调用方决定"算不算失败、要不要重启"。
fn run_build_process(
    command: &str,
    cwd: &str,
    env_vars: &str,
    timeout_secs: i64,
    job: Option<JobHandle>,
    on_spawn: impl FnOnce(u32),
    on_batch: impl FnMut(Vec<ToolCommandLogLine>) + Send + 'static,
) -> Result<BuildProcessResult, String> {
    let envs = crate::core::process::parse_env_vars(env_vars)?;
    let mut cmd = crate::core::process::build_command(command);
    if !cwd.trim().is_empty() { cmd.current_dir(cwd); }
    if !envs.is_empty() { cmd.envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str()))); }
    let mut child = cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("构建启动失败: {}", e))?;
    on_spawn(child.id());
    #[cfg(windows)]
    if let Some(job) = &job {
        if let Err(e) = job.assign_child(&child) {
            log::warn!("[nexus] 构建进程未纳入共享 Job Object（Nexus 异常退出时可能残留）: {}", e);
        }
    }
    #[cfg(not(windows))]
    let _ = &job;

    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => return kill_then(&mut child, "构建输出管道不可用（stdout）".into()),
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => return kill_then(&mut child, "构建输出管道不可用（stderr）".into()),
    };
    let out = ToolCmdOutput {
        pending: Arc::new(std::sync::Mutex::new(Vec::new())),
        readers_alive: Arc::new(std::sync::atomic::AtomicUsize::new(2)),
        signal: Arc::new(crate::core::process::LogSignal::new()),
        seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let stdout_collected: CollectedLines = Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let stderr_collected: CollectedLines = Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let stdout_handle = match spawn_stream_reader(
        &out,
        "stdout",
        Box::new(stdout),
        Arc::clone(&stdout_collected),
    ) {
        Ok(h) => h,
        Err(e) => return kill_then(&mut child, format!("创建构建 stdout 读取线程失败: {}", e)),
    };
    let stderr_handle = match spawn_stream_reader(
        &out,
        "stderr",
        Box::new(stderr),
        Arc::clone(&stderr_collected),
    ) {
        Ok(h) => h,
        Err(e) => return kill_then(&mut child, format!("创建构建 stderr 读取线程失败: {}", e)),
    };
    if let Err(e) = crate::core::process::spawn_log_flush_thread(
        "nexus-build-flush".to_string(),
        Arc::clone(&out.pending),
        Arc::clone(&out.readers_alive),
        Arc::clone(&out.signal),
        on_batch,
    ) {
        return kill_then(&mut child, format!("创建构建输出发射线程失败: {}", e));
    }

    let deadline = if timeout_secs > 0 {
        // checked_add：旧库里可能存着极大的超时值，溢出会 panic（审计）。溢出时按不限制处理。
        std::time::Instant::now().checked_add(Duration::from_secs(timeout_secs as u64))
    } else {
        None
    };
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if let Some(d) = deadline {
                    if std::time::Instant::now() >= d {
                        timed_out = true;
                        if let Err(e) = crate::core::process::kill_process_tree(child.id()) {
                            log::warn!("[nexus] 构建超时后结束进程树失败: {}", e);
                        }
                        break child.wait()
                            .map_err(|e| format!("等待构建进程退出失败: {}", e))?;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                let _ = crate::core::process::kill_process_tree(child.id());
                return Err(format!("等待构建进程状态失败: {}", e));
            }
        }
    };

    // 构建命令自己退出但后代仍持有输出管道时，先清理后代再 join（同工具命令路径）
    #[cfg(windows)]
    {
        let grace = std::time::Instant::now() + Duration::from_millis(500);
        while (!stdout_handle.is_finished() || !stderr_handle.is_finished())
            && std::time::Instant::now() < grace
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !stdout_handle.is_finished() || !stderr_handle.is_finished() {
            let killed = crate::core::process::kill_descendants_of(child.id());
            log::warn!(
                "[nexus] 构建进程已退出，但输出管道仍被占用；已清理 {} 个后代进程",
                killed
            );
        }
    }
    // 超时只代表"还有后代持有管道、reader 等不到 EOF"，**不是构建失败**：退出码这里已经拿到。
    // 已读到的行照常返回，末尾注明可能不完整（旧实现直接 Err，把成功的构建报成失败）。
    let mut timed_out_streams: Vec<&str> = Vec::new();
    if !wait_reader(stdout_handle, "构建 stdout", READER_JOIN_TIMEOUT) {
        timed_out_streams.push("stdout");
    }
    if !wait_reader(stderr_handle, "构建 stderr", READER_JOIN_TIMEOUT) {
        timed_out_streams.push("stderr");
    }
    let mut all: Vec<(u64, String)> = take_collected(&stdout_collected);
    all.extend(take_collected(&stderr_collected));
    let output = merge_stream_output(all, &timed_out_streams);
    Ok(BuildProcessResult {
        success: status.success(),
        timed_out,
        exit_code: status.code(),
        output,
    })
}

/// 执行一次重启前构建（同步；由异步命令放进 spawn_blocking）。
///
/// 调用方已经先停止了服务；构建失败只返回错误（服务保持停止），成功才由调用方启动它。
/// 输出经 `[build]` 前缀流式写进服务日志（见 `build_logs_to_service_log` 的例外），
/// 失败原因里带回输出尾部，前端弹窗与 MCP 工具返回都能直接看到编译错误。
fn run_restart_build_blocking(
    app: &tauri::AppHandle,
    state: &AppState,
    info: &ServiceInfo,
    service_id: &str,
) -> Result<(), String> {
    let command = info.build_command.trim();
    if command.is_empty() { return Ok(()); }

    // 构建互斥由调用方在**停止服务之前**占位（见 `restart_service`）：并发触发必须在
    // 停止/构建之前就被拒绝，否则第二个触发会白白停掉服务、打乱第一个的停止代际。

    #[cfg(windows)]
    let job = state.process_mgr.job_arc();
    #[cfg(not(windows))]
    let job: Option<JobHandle> = None;

    let sink = log_sink(app);
    let app_for_flush = app.clone();
    let key = service_id.to_string();
    let stream_to_log = build_logs_to_service_log(info);
    // 与 build_and_start / restart 占位时用的 run_id 一致：停止路径按它杀构建进程树
    let build_run_id = format!("build:{}", service_id);
    let result = run_build_process(
        command,
        &info.cwd,
        &info.env_vars,
        info.build_timeout_secs,
        job,
        |pid| state.tool_cmds.set_pid_by_run_id(&build_run_id, pid),
        move |batch: Vec<ToolCommandLogLine>| {
            if !stream_to_log { return; }
            let state = app_for_flush.state::<AppState>();
            let texts: Vec<String> = batch.into_iter()
                .map(|l| format!("[build] {}", l.data))
                .collect();
            state.process_mgr.append_external_lines(&key, "build", texts, &sink);
        },
    ).map_err(|e| format!("服务「{}」{}", info.name, e))?;

    if result.timed_out {
        return Err(format!(
            "服务「{}」构建超时（{} 秒），已终止构建；服务保持停止",
            info.name, info.build_timeout_secs
        ));
    }
    if !result.success {
        let code = result.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "无".into());
        log::warn!("[nexus] 服务 {} 重启前构建失败（退出码 {}）", service_id, code);
        return Err(format!(
            "服务「{}」构建失败（退出码 {}），服务保持停止。\n{}",
            info.name, code, build_output_tail(&result.output)
        ));
    }
    log::info!("[nexus] 服务 {} 重启前构建成功", service_id);
    Ok(())
}

/// 按需执行服务配置的重启前构建（读配置 → 跑构建）。返回是否真的执行了构建。
async fn run_configured_build(app: &tauri::AppHandle, service_id: &str) -> Result<bool, String> {
    let info = {
        let state = app.state::<AppState>();
        get_service_info(&state.db, service_id)?
    };
    if info.build_command.trim().is_empty() {
        return Ok(false);
    }
    let app = app.clone();
    let sid = service_id.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        run_restart_build_blocking(&app, &state, &info, &sid)
    }).await.map_err(|e| format!("构建任务失败: {}", e))??;
    Ok(true)
}

/// 重启服务（**纯重启**：停止 + 启动，不执行构建）。
///
/// 构建是独立动作：`build_and_restart_service`（先停 → 构建 → 启动）与
/// `build_and_start_service`（未运行时构建并启动）。“重启”保持可预期、无编译副作用；
/// 文件变更自动重启与 AI 改代码后重启这类“重新构建新代码”的场景走带构建的版本。
#[tauri::command]
pub async fn restart_service(app: tauri::AppHandle, service_id: String) -> Result<(), String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    restart_service_impl(app, service_id).await
}

/// 构建并重启：**先停止服务 → 构建 → 成功才启动**（运行中/未运行都可用）。
///
/// 先停是为了让构建能覆盖运行中的产物（Windows 下运行中的 jar/exe 被文件锁占用）；
/// 构建失败时服务保持停止，返回构建错误与输出尾部。
/// 未配置构建命令时等价于普通重启。
#[tauri::command]
pub async fn build_and_restart_service(app: tauri::AppHandle, service_id: String) -> Result<(), crate::error::AppError> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    let info = {
        let state = app.state::<AppState>();
        get_service_info(&state.db, &service_id)?
    };
    // 构建互斥：必须在**停止服务之前**占位。并发触发直接报"正在构建中"，
    // 不能让它先停掉服务、再把前一次构建的停止代际打乱。
    let _build_guard = {
        let state = app.state::<AppState>();
        state.tool_cmds.reserve(&format!("build:{}", service_id))
            .map_err(|_| format!("服务「{}」正在构建中，请稍后再试", info.name))?
    };

    // 先停：构建可能覆盖运行中的产物，不能边跑边写。停止失败就不构建。
    stop_service(app.clone(), service_id.clone()).await?;
    // 构建期间用户又点了停止：代际会变，构建完成后不能再把服务拉起来。
    let stop_epoch = {
        let state = app.state::<AppState>();
        state.process_mgr.stop_epoch(&service_id)
    };
    let build_result = run_configured_build(&app, &service_id).await;
    // 构建期间用户点了停止（stop_service 会先终止构建）：按"已取消"返回——
    // 构建被终止的非零退出码不能伪装成"构建失败"。未被停止时构建失败照常带出原因。
    let epoch_now = {
        let state = app.state::<AppState>();
        state.process_mgr.stop_epoch(&service_id)
    };
    if epoch_now != stop_epoch {
        return Err(crate::error::AppError::new("build_cancelled", "服务在构建期间被停止，已取消构建与启动"));
    }
    build_result?;
    // 构建输出已经写进日志缓冲，启动时保留它
    start_service_inner(app, service_id, true)
        .await
        .map_err(crate::error::AppError::from)
}

/// 构建并启动（用于已停止的服务）：构建成功才启动；失败返回原因，不启动。
#[tauri::command]
pub async fn build_and_start_service(app: tauri::AppHandle, service_id: String) -> Result<(), crate::error::AppError> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    let info = {
        let state = app.state::<AppState>();
        get_service_info(&state.db, &service_id)?
    };
    if info.build_command.trim().is_empty() {
        return Err(format!("服务「{}」未配置重启前构建命令", info.name).into());
    }
    {
        let state = app.state::<AppState>();
        state.process_mgr.tick();
        if state.process_mgr.is_running(&service_id)
            || crate::commands::boot::live_boot_service(&service_id).is_some()
        {
            return Err(format!(
                "服务「{}」已在运行；如需重新构建并重启，请使用「构建并重启」",
                info.name
            ).into());
        }
    }
    let _build_guard = {
        let state = app.state::<AppState>();
        state.tool_cmds.reserve(&format!("build:{}", service_id))
            .map_err(|_| format!("服务「{}」正在构建中，请稍后再试", info.name))?
    };
    let stop_epoch = {
        let state = app.state::<AppState>();
        state.process_mgr.stop_epoch(&service_id)
    };
    let build_result = run_configured_build(&app, &service_id).await;
    // 同 restart_service：构建期间被显式停止时按"已取消"返回，不让终止构建的退出码
    // 显示成构建失败
    let epoch_now = {
        let state = app.state::<AppState>();
        state.process_mgr.stop_epoch(&service_id)
    };
    if epoch_now != stop_epoch {
        return Err(crate::error::AppError::new("build_cancelled", "服务在构建期间被停止，已取消构建与启动"));
    }
    build_result?;
    // 构建输出已经写进日志缓冲，启动时保留它
    start_service_inner(app, service_id, true)
        .await
        .map_err(crate::error::AppError::from)
}

/// 重启的执行段（不构建）：stop + start 两段等待 → 异步执行。
async fn restart_service_impl(
    app: tauri::AppHandle,
    service_id: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let info = get_service_info(&state.db, &service_id)?;
        let configured = crate::core::boot::BootMode::parse(&info.boot_credential_mode)
            .unwrap_or(crate::core::boot::BootMode::S4u);
        let boot_active = info.boot_enabled;
        let owned = crate::commands::boot::boot_owned_mode(&service_id);
        state.process_mgr.tick();
        // 本地与启动器同时有实例（历史遗留）时先收掉本地那份；只有本地实例时直接本地重启，
        // 不能因为配置了开机启动就把 restart 发给 runner——那会双开。
        let boot_live = crate::commands::boot::live_boot_service(&service_id).is_some();
        if state.process_mgr.is_running(&service_id) {
            if boot_live {
                if let Err(e) = state.process_mgr.stop(&service_id) {
                    log::warn!("重启服务时停止重复的本地实例失败: {}", e);
                }
            } else {
                let envs = crate::core::process::parse_env_vars(&info.env_vars)?;
                return state.process_mgr.restart(crate::core::process::ServiceSpawn {
                    project_id: &info.project_id, service_id: &service_id, name: &info.name,
                    command: &info.command, cwd: &info.cwd, env_vars: &envs, log_sink: log_sink(&app),
                    health_check: parse_health(&info.health_check),
                    crash_restart: info.crash_restart,
                }).map_err(|e| format!("服务「{}」{}", info.name, e));
            }
        }
        // 服务改了凭据模式但旧 runner 还在跑：先停旧模式，再在新模式里启动
        if let Some(old) = owned {
            if boot_active {
                if old != configured {
                    crate::commands::boot::send_service_command(old, "stop", &service_id)
                        .map_err(|e| format!("服务「{}」{}", info.name, e))?;
                    if crate::commands::boot::runner_reachable_now(configured) {
                        return crate::commands::boot::send_service_command(configured, "start", &service_id)
                            .map_err(|e| format!("服务「{}」{}", info.name, e));
                    }
                    return Err(format!(
                        "服务「{}」已停止旧模式进程，但 {} 启动器未运行/未安装，无法按新模式启动",
                        info.name,
                        configured.display()
                    ));
                }
                return crate::commands::boot::send_service_command(old, "restart", &service_id)
                    .map_err(|e| format!("服务「{}」{}", info.name, e));
            }
            // 已取消开机启动：让拥有它的 runner 先停下，然后走本地重启（交接）。
            // 不这样做的话，runner 的 manifest 里已经没有它，restart 命令必然失败。
            crate::commands::boot::send_service_command(old, "stop", &service_id)
                .map_err(|e| format!("服务「{}」{}", info.name, e))?;
        }
        // 没有可达的 owner、但 state 里仍有存活实例（旧版遗留 / runner 已退出）：
        // 先按 PID 兜底结束，避免“重启”变成在同一台机器上再起一份。
        // 必须排在“配置为开机启动且新模式可达”之前——否则旧版实例还活着就又启动一份。
        if let Some((_, st)) = crate::commands::boot::live_boot_service(&service_id) {
            if let Some(pid) = st.pid {
                crate::core::process::kill_process_tree(pid)
                    .map_err(|e| format!("结束开机启动实例失败（PID {}）：{}", pid, e))?;
            }
            if boot_active {
                if crate::commands::boot::runner_reachable_now(configured) {
                    // 遗留实例已清理，交给目标模式的启动器重启
                    return crate::commands::boot::send_service_command(configured, "restart", &service_id)
                        .map_err(|e| format!("服务「{}」{}", info.name, e));
                }
                return Err(format!(
                    "已结束启动器退出后留下的实例（PID {}）；该服务配置为开机启动且启动器未运行，本地重启已被阻止。请到「设置 > 服务开机启动」启动/修复启动器，或先关闭开机启动。",
                    st.pid.unwrap_or(0)
                ));
            }
        }
        if boot_active && crate::commands::boot::runner_reachable_now(configured) {
            return crate::commands::boot::send_service_command(configured, "restart", &service_id)
                .map_err(|e| format!("服务「{}」{}", info.name, e));
        }
        if boot_active {
            return Err(format!(
                "服务「{}」配置为开机启动，但对应启动器未运行；本地重启已被阻止。请到「设置 > 服务开机启动」启动/修复启动器，或先关闭该服务的开机启动。",
                info.name
            ));
        }
        let envs = crate::core::process::parse_env_vars(&info.env_vars)?;
        state.process_mgr.restart(crate::core::process::ServiceSpawn {
            project_id: &info.project_id, service_id: &service_id, name: &info.name,
            command: &info.command, cwd: &info.cwd, env_vars: &envs, log_sink: log_sink(&app),
            health_check: parse_health(&info.health_check),
            crash_restart: info.crash_restart,
        }).map_err(|e| format!("服务「{}」{}", info.name, e))
    }).await.map_err(|e| format!("重启服务任务失败: {}", e))?
}


/// 运行状态总览：运行中 + 意外失败（前端分别渲染运行态与失败态）
///
/// 只读快照：生命周期推进（崩溃判定/游离进程认领/日志文件发现）由 `lib.rs` 的 2 秒
/// 后台心跳负责。这里不再 `running()`（那会再 tick 一次），否则 20 次/分钟的前端轮询
/// 会把同一套 `try_wait`/快照工作重复付一遍。
#[tauri::command]
pub async fn get_running(app: tauri::AppHandle) -> Result<ProcessStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 本地进程 + runner 状态合并。外部服务**不收养进 ProcessManager**：
        // 这里只是把 runner 的快照并进展示层，Nexus 退出时 stop_all 仍然只碰本地进程。
        // 心跳线程在时读快照；它创建失败时退回 running()（先 tick），否则崩溃判定/认领无人推进。
        let details = if crate::core::process::LIFECYCLE_TICKER_ALIVE
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            state.process_mgr.snapshot_running_detail()
        } else {
            state.process_mgr.running();
            state.process_mgr.snapshot_running_detail()
        };
        // 一次快照 + 一次端口表，给所有服务一起映射（不要每个服务各查一次）
        let proc_snapshot = crate::core::winproc::snapshot_processes();
        // 子进程索引也一次建好、所有 root 共用（审计：旧实现每个 root 重建一次）
        let children_index = crate::core::winproc::children_index(&proc_snapshot);
        let ports_by_pid = crate::core::ports::listening_ports_by_pid();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        // 审计：未就绪的 TCP 健康检查原本在 map 闭包里**串行**探测（最坏 服务数×300ms）。
        // 先并发探测所有候选（std::thread::scope 借用 details），结果按 index 给 evaluate_phase 用。
        let tcp_results: Vec<Option<bool>> = {
            let probes: Vec<(usize, &str, u16)> = details
                .iter()
                .enumerate()
                .filter(|(_, d)| !d.health_ready)
                .filter_map(|(i, d)| match &d.health_check {
                    HealthCheck::Tcp { host, port, .. } => Some((i, host.as_str(), *port)),
                    _ => None,
                })
                .collect();
            let mut results: Vec<Option<bool>> = vec![None; details.len()];
            if !probes.is_empty() {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = probes
                        .iter()
                        .map(|&(i, host, port)| {
                            scope.spawn(move || {
                                (
                                    i,
                                    crate::core::health::tcp_ready_with_timeout(
                                        host,
                                        port,
                                        Duration::from_millis(300),
                                    ),
                                )
                            })
                        })
                        .collect();
                    for h in handles {
                        if let Ok((i, ok)) = h.join() {
                            results[i] = Some(ok);
                        }
                    }
                });
            }
            results
        };

        let mut running: Vec<RunningService> = details.into_iter()
            .enumerate()
            .map(|(idx, d)| {
                let mut pids = d.pids.clone();
                for root in &d.pids {
                    pids.extend(crate::core::winproc::descendants_in(*root, &children_index));
                }
                pids.sort_unstable();
                pids.dedup();
                let elapsed_ms = now_ms.saturating_sub(d.started_at);
                // 懒探测：只有配置了对应检查才会真的连 TCP / 扫日志；已经通过的不再重复探测
                let phase = if d.health_ready {
                    "ready"
                } else {
                    let tcp_ok = || match &d.health_check {
                        HealthCheck::Tcp { .. } => tcp_results[idx].unwrap_or(false),
                        _ => false,
                    };
                    let log_ok = || match &d.health_check {
                        // 只看本次运行的日志缓冲（启动时已清空）。**不直接读跟随的日志文件**:
                        // 文件里可能保留着上一次运行的旧关键字，会让服务刚一启动就"已就绪"。
                        // 跟随线程读到的**新**内容同样会写进这个缓冲（stream=file），
                        // 所以这里已经覆盖"服务把日志写进文件"的情况。
                        HealthCheck::LogContains { pattern, .. } => {
                            state.process_mgr.logs_contain(&d.service_id, pattern)
                        }
                        _ => false,
                    };
                    crate::core::health::evaluate_phase(
                        &d.health_check,
                        elapsed_ms,
                        elapsed_ms >= READY_GRACE_MS,
                        tcp_ok,
                        log_ok,
                    )
                };
                let health_note = match &d.health_check {
                    HealthCheck::None => None,
                    check => Some(crate::core::health::describe(check)),
                };
                if phase == "ready" && !d.health_ready && !matches!(&d.health_check, HealthCheck::None) {
                    state.process_mgr.mark_health_ready(&d.service_id);
                }
                if phase == "unready" {
                    if let Some(note) = &health_note {
                        // 本次运行第一次超时时写一条系统日志（不结束进程）
                        state.process_mgr.mark_health_unready(&d.service_id, note);
                    }
                }
                RunningService {
                    service_id: d.service_id,
                    project_id: d.project_id,
                    followed_log: d.followed_log,
                    source: "local".into(),
                    phase: phase.to_string(),
                    health_note,
                    listening_ports: crate::core::ports::service_ports(&pids, &ports_by_pid),
                }
            })
            .collect();
        let local_ids: std::collections::HashSet<String> =
            running.iter().map(|r| r.service_id.clone()).collect();

        let mut failed = state.process_mgr.failed();
        // 失败日志可能比 tick 晚一拍才被 reader 线程刷进缓冲（try_wait 看到退出时管道
        // 未必读干净）。轮询时对还没识别出端口冲突的失败项补扫一次：找到就带上，
        // 找不到也只是几百行字符串扫描，不影响轮询成本。
        for f in &mut failed {
            if f.port_conflict.is_none() {
                f.port_conflict = state.process_mgr.bind_conflict_from_logs(&f.service_id);
            }
        }
        let local_failed: std::collections::HashSet<String> =
            failed.iter().map(|f| f.service_id.clone()).collect();

        // 开机服务：只要**进程还活着**就并进运行列表，不以 runner 心跳为门槛。
        // 否则 runner 退出/卡住后，它拉起的服务在界面上会全部“消失”，连带日志入口也没了
        // （用户实际遇到的就是这个）。pid + 启动时刻的校验在 boot::service_alive 里。
        for info in crate::commands::boot::boot_running_services() {
            if !local_ids.contains(&info.service_id) {
                let mut pids = Vec::new();
                if let Some(pid) = info.pid {
                    pids.push(pid);
                    pids.extend(crate::core::winproc::descendants_in(pid, &children_index));
                }
                running.push(RunningService {
                    service_id: info.service_id,
                    project_id: info.project_id,
                    followed_log: None,
                    source: "boot".into(),
                    phase: info.phase,
                    // 开机服务由启动器按 manifest 的 check 判定；状态里已给出 phase，
                    // 这里不重复解析（GUI 不持有 manifest 的检查详情）
                    health_note: None,
                    listening_ports: crate::core::ports::service_ports(&pids, &ports_by_pid),
                });
            }
        }
        for f in crate::commands::boot::boot_failed_services() {
            if !local_failed.contains(&f.service_id) && !local_ids.contains(&f.service_id) {
                failed.push(f);
            }
        }
        // 记住每个服务实际监听的端口：它停止后，下次启动前用"上次端口"做冲突预检
        for svc in &running {
            state.process_mgr.remember_last_ports(&svc.service_id, &svc.listening_ports);
        }
        Ok(ProcessStatus { running, failed })
    }).await.map_err(|e| format!("获取运行状态任务失败: {}", e))?
}


/// 读取服务的日志快照。
///
/// 异步 + spawn_blocking：`get_logs` 在全局日志锁内取快照（元素是 `Arc<LogLine>`，
/// 锁内只拷指针），随后的 IPC 序列化在这条阻塞线程上完成——不占用 IPC 请求线程，
/// 也不把 2000 行字符串的序列化成本压在日志锁上。
#[tauri::command]
pub async fn get_service_logs(app: tauri::AppHandle, service_key: String) -> Result<Vec<Arc<LogLine>>, String> {
    if service_key.trim().is_empty() { return Err("服务标识不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let local = state.process_mgr.get_logs(&service_key);
        if !local.is_empty() {
            return Ok(local);
        }
        // 本地没有缓冲：只有“开机启动器拥有/曾拥有”的服务才回落到 boot 日志文件，
        // 否则一个普通本地服务会读到同 id 的历史 boot 日志（曾开过开机启动后关掉的情况）。
        let Some(mode) = crate::commands::boot::service_log_mode(&state.db, &service_key) else {
            return Ok(Vec::new());
        };
        // 日志文件按 service_id 命名，读尾部作为快照；前端在日志面板打开期间会增量轮询。
        Ok(crate::commands::boot::read_boot_log_tail(mode, &service_key, 2 * 1024 * 1024)
            .unwrap_or_default())
    }).await.map_err(|e| format!("读取服务日志任务失败: {}", e))?
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::start_control::ProjectStartControl;
    use crate::core::tool_cmd_table::RunningToolCmd;

    /// 批量启动的列清单要能在真实 schema 上执行；旧行/未配置时默认阻断。
    #[test]
    fn test_project_start_select_reads_health_required_default() {
        let conn = rusqlite::Connection::open_in_memory().expect("内存库");
        crate::database::init_schema(&conn).expect("建表");
        conn.execute(
            "INSERT INTO projects (id, name, path) VALUES ('p', 'P', 'C:/p')", [],
        ).expect("插入项目");
        conn.execute(
            "INSERT INTO services (id, project_id, name) VALUES ('s', 'p', 'svc')", [],
        ).expect("插入服务");
    let mut stmt = conn
        .prepare(crate::database::services::PROJECT_START_SELECT)
        .expect("列清单必须与 schema 一致");
        let (required, check): (i32, String) = stmt.query_row(["p"], |row| {
            Ok((row.get("health_required")?, row.get("health_check")?))
        }).expect("读取批量启动行");
        assert_eq!(required, 1, "旧行/未配置 → 默认阻断");
        assert_eq!(check, "", "未配置就绪检查");
    }

    /// 取消控制：停止能中断当前轮；新一轮取代旧一轮；结束只清理自己的代次。
    #[test]
    fn test_project_start_control_cancel_and_supersede() {
        let ctrl = ProjectStartControl::default();
        let run1 = ctrl.begin("p1");
        assert!(ctrl.can_continue("p1", run1));
        assert_eq!(ctrl.if_active("p1", run1, || 7), Some(7), "有效代次应执行");

        ctrl.cancel("p1");
        assert!(!ctrl.can_continue("p1", run1), "取消后不再继续");
        assert_eq!(ctrl.if_active("p1", run1, || 7), None, "取消后不得 spawn");

        // 新一轮取代旧一轮：旧轮即使没被显式 cancel 也必须退出
        let run2 = ctrl.begin("p1");
        assert!(ctrl.can_continue("p1", run2));
        assert!(!ctrl.can_continue("p1", run1), "旧代次被取代");
        assert_eq!(ctrl.if_active("p1", run1, || 7), None);

        // 旧轮收尾不能删掉新轮的记录
        ctrl.finish("p1", run1);
        assert!(ctrl.can_continue("p1", run2), "旧轮 finish 不得误清新轮");
        ctrl.finish("p1", run2);
        assert!(!ctrl.can_continue("p1", run2), "本代次结束后不再有效");

        // 不同项目互不影响
        let a = ctrl.begin("pa");
        let b = ctrl.begin("pb");
        ctrl.cancel("pa");
        assert!(ctrl.can_continue("pb", b));
        assert!(!ctrl.can_continue("pa", a));
    }

    /// 阻断判据：没有检查时无可等待；只有"有检查且未关闭阻断"才等。
    #[test]
    fn test_waits_for_readiness() {
        use crate::core::health::HealthCheck;
        let tcp = HealthCheck::Tcp { host: "127.0.0.1".into(), port: 3306, timeout_secs: 60 };
        assert!(waits_for_readiness(&tcp, true), "有检查 + 阻断开 → 等");
        assert!(!waits_for_readiness(&tcp, false), "关闭阻断 → 不等，检查仍用于运行态");
        assert!(!waits_for_readiness(&HealthCheck::None, true), "没有检查 → 无可等待");
        assert!(!waits_for_readiness(&HealthCheck::None, false));
    }

    /// 系统通知只覆盖**最终失败**：本地开着崩溃自动重启时由放弃事件通知，
    /// 开机启动服务的失败表本身就是最终态。
    #[test]
    fn test_should_notify_failure_only_for_final_failures() {
        let make = |source: &str, crash_restart: bool| crate::core::process::FailedService {
            service_id: "s".into(),
            service_name: "svc".into(),
            exit_code: Some(1),
            timestamp: "t".into(),
            source: source.into(),
            port_conflict: None,
            uptime_ms: Some(60_000),
            crash_restart,
        };
        assert!(!should_notify_failure(&make("local", true)),
            "本地自动重启开着：瞬态崩溃不通知，等放弃事件");
        assert!(should_notify_failure(&make("local", false)),
            "本地关闭自动重启：失败即最终态");
        assert!(should_notify_failure(&make("boot", true)),
            "开机服务进失败表即最终态");
        assert!(should_notify_failure(&make("boot", false)));
    }

    #[test]
    fn test_phase_grace_period() {
        // 未配置就绪检查：宽限期内 starting（解决"刚起来就绿灯"），满 1 秒 ready
        let none = crate::core::health::HealthCheck::None;
        let phase = |elapsed: u64| crate::core::health::evaluate_phase(
            &none,
            elapsed,
            elapsed >= READY_GRACE_MS,
            || panic!("None 检查不应探测 TCP"),
            || panic!("None 检查不应探测日志"),
        );
        assert_eq!(phase(0), "starting");
        assert_eq!(phase(999), "starting");
        assert_eq!(phase(1_000), "ready");
        assert_eq!(phase(99_999), "ready");
    }

    /// 启停所有权路由的真值表：本地/开机启动器同时存在时，任何组合都不能起第二份。
    #[test]
    fn test_decide_start_route_truth_table() {
        use StartRoute::*;
        // 本地已在跑：无论开机配置如何，一律 AlreadyLocal
        assert_eq!(decide_start_route(true, false, false, false), AlreadyLocal);
        assert_eq!(decide_start_route(true, true, true, false), AlreadyLocal);
        assert_eq!(decide_start_route(true, true, true, true), AlreadyLocal);

        // 开机启动 + 启动器可达：已跑则拒绝重复启动，否则交给 runner
        assert_eq!(decide_start_route(false, true, true, true), BootAlreadyLive);
        assert_eq!(decide_start_route(false, true, true, false), BootStart);

        // 开机启动 + 启动器不可达：绝不落回本地
        assert_eq!(decide_start_route(false, true, false, true), BootUnreachableLive);
        assert_eq!(decide_start_route(false, true, false, false), BootUnreachable);

        // 非开机启动：runner 里仍有实例则阻止本地启动，否则本地启动
        assert_eq!(decide_start_route(false, false, false, true), LocalBlockedByLiveBoot);
        assert_eq!(decide_start_route(false, false, false, false), Local);
    }

    // ── 工具命令执行路径（ARCH-25 / NEW-24④）─────────────────────────────
    //
    // 为什么这组用例此前写不出来：整条路径挂在**进程全局 static 表**上，命令签名又带
    // `State<AppState>` 与 `AppHandle`——表拿不到、应用构造不出来，于是四段修过的 bug
    // （原子占位 / kill_then 早退回收 / 超时 pid 复核 / SEC-11 复核）一段回归测试都没有。
    // 表与发送端改成注入之后，这里可以各自建一张表，用**真实进程**驱动整条路径。
    //
    // 起进程一律走 `core::process::build_command`（与线上同一条构造路径，见 spawn_guard 的
    // EXEMPT），用例内不出现裸的 `Command::new`。

    /// 记录用的发送端：把每一次批量事件原样收下来（不 emit 任何东西）
    fn recording_sink() -> (ToolCmdLogSink, Arc<std::sync::Mutex<Vec<ToolCommandLogBatchPayload>>>) {
        let got: Arc<std::sync::Mutex<Vec<ToolCommandLogBatchPayload>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: ToolCmdLogSink = {
            let got = Arc::clone(&got);
            Arc::new(move |payload| got.lock().expect("sink 锁").push(payload))
        };
        (sink, got)
    }

    /// 什么都不发的空发送端
    fn noop_sink() -> ToolCmdLogSink {
        Arc::new(|_| {})
    }

    /// 收集发送端收到过的所有行（发射线程是独立线程，调用方需要**等**它送完最后一批）
    fn sink_lines(got: &Arc<std::sync::Mutex<Vec<ToolCommandLogBatchPayload>>>) -> Vec<String> {
        got.lock()
            .expect("sink 锁")
            .iter()
            .flat_map(|b| b.lines.iter().map(|l| l.data.clone()))
            .collect()
    }

    /// 一条"活着、不读 stdin、也不产生任何输出"的长命令。
    ///
    /// 不用 `timeout`/`pause`：`timeout` 在没有控制台输入时直接报错退出，`pause` 会挂住
    /// 整个控制台，两者在不同 Windows 版本上的行为还不一致。`ping -n N` 的墙钟是确定的
    /// （约 N-1 秒），`core/process.rs` 的测试同样拿它当长命令。
    fn sleep_cmd(secs: u32) -> String {
        format!("ping -n {} 127.0.0.1 > NUL", secs)
    }

    /// 按指定启动时间登记一条表项。
    ///
    /// `RunTableGuard::set_pid` 总是取**当前真实**的启动时间，于是"启动时间对不上"
    /// （SEC-11 要防的 pid 复用）没法从外部构造出来——只能直接写表。
    /// `tests` 是 `commands::process` 的子模块，父模块的私有字段在这里可见。
    fn seed(table: &ToolCmdTable, run_id: &str, pid: u32, started_at: Option<u64>) {
        table
            .entries
            .lock()
            .expect("运行表锁")
            .insert(run_id.to_string(), RunningToolCmd { pid, started_at });
    }

    /// 起一个真实的长命进程当"受害者"（pid 身份复核类用例需要它）
    #[cfg(windows)]
    fn spawn_victim(secs: u32) -> std::process::Child {
        let mut cmd = crate::core::process::build_command(&sleep_cmd(secs));
        // 与生产同一条路径；这里额外收口只为不依赖 CWD（`ping` 是系统命令，绝对安全）
        cmd.env("NoDefaultCurrentDirectoryInExePath", "1");
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("起受害者进程")
    }

    /// pid 是否仍在运行。
    ///
    /// 判据用**句柄**（`GetExitCodeProcess`）而不是 `process_start_time_millis`：后者是
    /// "身份未变"的判据，进程被结束后只要还有句柄（例如控制台宿主）没关，`OpenProcess`
    /// 照样成功——`core/process.rs` 的 `wait_gone` 就是被它骗过才改成句柄的。
    #[cfg(windows)]
    fn is_alive(pid: u32) -> bool {
        crate::core::winproc::OwnedProcess::open(pid)
            .map(|h| h.is_alive())
            .unwrap_or(false)
    }

    /// 等进程真的不再运行（taskkill 是异步收尾，杀与"查不到"之间有一个窗口）
    #[cfg(windows)]
    fn wait_gone(pid: u32) -> bool {
        for _ in 0..60 {
            if !is_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// 收掉受害者进程（用例正常结束时调用；失败时它也会自己跑完，`ping -n 20` 约 19 秒）
    #[cfg(windows)]
    fn reap_victim(pid: u32, child: &mut std::process::Child) {
        let _ = crate::core::process::kill_process_tree(pid);
        let _ = child.wait();
    }

    /// 等运行表里出现真实 pid（spawn 成功即由 `set_pid` 登记）
    #[cfg(windows)]
    fn wait_for_pid(table: &ToolCmdTable, run_id: &str) -> Option<u32> {
        for _ in 0..500 {
            if let Some(e) = table.peek(run_id) {
                if e.pid != 0 {
                    return Some(e.pid);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    // ── ① 原子占位 ────────────────────────────────────────────────

    /// 同一 run_id 的第二次占位必须被拒，且**不覆盖**第一次的表项。
    ///
    /// 原实现是 spawn 之前查重、spawn 之后 insert，两步之间隔着进程创建：并发同 run_id 时
    /// 双双通过查重，后者覆盖前者的表项——先启动的进程从此失去终止句柄
    /// （`timeout_secs: 0` 的长构建会一直跑到进程树自己结束）。
    #[test]
    fn test_reserve_rejects_duplicate_run_id_and_reclaims_on_drop() {
        let table = ToolCmdTable::new();
        let guard = table.reserve("run-dup").expect("首次占位应当成功");
        assert_eq!(table.peek("run-dup").map(|e| e.pid), Some(0), "占位项先记 pid=0");

        // 手写 match 而不是 expect_err：`RunTableGuard` 不该为了测试去 derive Debug
        let err = match table.reserve("run-dup") {
            Ok(_) => panic!("同一 run_id 二次占位必须被拒"),
            Err(e) => e,
        };
        assert!(err.contains("已被占用"), "错误信息要说清原因，实际: {}", err);
        assert_eq!(table.peek("run-dup").map(|e| e.pid), Some(0), "被拒的请求不该改动表项");

        // 守卫 drop（= 命令跑完）之后同一个 run_id 必须能再用：否则前端重跑一次就永久"已被占用"
        drop(guard);
        assert!(table.peek("run-dup").is_none(), "守卫 drop 后表项必须回收");
        let again = table.reserve("run-dup").expect("回收后应能重新占位");
        drop(again);
    }

    /// 并发占同一 run_id 时**只能有一个赢家**。
    ///
    /// 这条才是原子占位的真回归：顺序调用复现不出原 bug（"先查重、spawn 后再 insert"的
    /// 窗口只在两个请求同时进来时张开），而它一旦复发，输的那个请求会覆盖赢家的表项。
    #[test]
    fn test_concurrent_reserve_has_exactly_one_winner() {
        const N: usize = 8;
        let table = ToolCmdTable::new();
        let winners = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let start = Arc::new(std::sync::Barrier::new(N));
        let release = Arc::new(std::sync::Barrier::new(N));
        let mut handles = Vec::new();
        for _ in 0..N {
            let table = table.clone();
            let winners = Arc::clone(&winners);
            let (start, release) = (Arc::clone(&start), Arc::clone(&release));
            handles.push(std::thread::spawn(move || {
                start.wait(); // 让 N 个线程尽量同时冲进 reserve
                // 赢家必须**握着守卫**等到所有人都试过，否则它一松手后面的人就"成功"了
                let guard = table.reserve("run-race");
                let won = guard.is_ok();
                if won {
                    winners.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                release.wait();
                drop(guard);
                won
            }));
        }
        let results: Vec<bool> = handles.into_iter().map(|h| h.join().expect("线程不应 panic")).collect();
        assert_eq!(results.iter().filter(|w| **w).count(), 1, "只能有一个赢家");
        assert_eq!(winners.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(table.peek("run-race").is_none(), "所有守卫都 drop 之后表项必须清空");
    }

    // ── ② stop_tool_command 的 SEC-11 复核 ────────────────────────

    /// 登记过启动时间、但**当前 pid 的启动时间对不上**时必须拒绝终止。
    ///
    /// 这正是 pid 回收场景：命令早就结束，pid 分给了无关进程，此时 taskkill /T /F 会杀一棵
    /// 别人的进程树。用例里的"无关进程"是真的——所以"没杀"直接可观测（受害者还活着），
    /// 不是只看返回值。
    #[cfg(windows)]
    #[test]
    fn test_stop_refuses_when_pid_start_time_mismatches() {
        let table = ToolCmdTable::new();
        let mut victim = spawn_victim(20);
        let pid = victim.id();
        let real_start = crate::core::process::process_start_time_millis(pid).expect("受害者应存活");

        // 判据是**精确相等**，差 1 毫秒就足够构造出"对不上"
        seed(&table, "run-reuse", pid, Some(real_start + 1));
        let err = stop_tool_command_inner(&table, "run-reuse").expect_err("启动时间对不上时必须拒绝");
        assert!(err.contains("已被系统复用"), "错误要说明是 pid 复用，实际: {}", err);
        assert!(is_alive(pid), "被拒绝的停止绝不能杀掉无关进程 (pid={})", pid);

        reap_victim(pid, &mut victim);
    }

    /// 正面控制：启动时间**一致**时必须真的终止。
    /// 没有这条，上面那条可以靠"一律拒绝"通过——那会让「停止」按钮整个失效。
    #[cfg(windows)]
    #[test]
    fn test_stop_kills_when_pid_identity_matches() {
        let table = ToolCmdTable::new();
        let mut victim = spawn_victim(20);
        let pid = victim.id();
        seed(&table, "run-match", pid, crate::core::process::process_start_time_millis(pid));

        stop_tool_command_inner(&table, "run-match").expect("身份一致时应当终止");
        assert!(wait_gone(pid), "停止后进程不该还在运行 (pid={})", pid);
        let _ = victim.wait();
    }

    /// 「构建中停止」的底层保证：构建占位（pid=0）时不可停止，spawn 后回填 pid
    /// 才能按 `build:<service_id>` 真的终止构建进程树。
    ///
    /// 没有回填这一步，stop_service 里的停止分支永远只会得到"正在启动中"，
    /// 用户点停止后构建仍会跑完——这正是"构建一半想停止"要防的事。
    #[cfg(windows)]
    #[test]
    fn test_build_pid_registration_enables_stop() {
        let table = ToolCmdTable::new();
        let mut victim = spawn_victim(20);
        let pid = victim.id();
        let run_id = "build:svc-build-stop";
        let _guard = table.reserve(run_id).expect("构建占位");

        // 占位阶段（pid=0）：停止必须被拒绝，而不是去杀 0 号/未知进程
        let err = stop_tool_command_inner(&table, run_id).expect_err("pid=0 时必须拒绝");
        assert!(err.contains("启动中"), "错误应说明还在启动中，实际: {}", err);

        table.set_pid_by_run_id(run_id, pid);
        stop_tool_command_inner(&table, run_id).expect("登记真实 pid 后应当终止构建");
        assert!(wait_gone(pid), "构建进程应被终止 (pid={})", pid);
        let _ = victim.wait();
    }

    // ── ③ 超时分支 ───────────────────────────────────────────────

    /// 超时分支必须把进程真的杀干净，并且如实报告。
    ///
    /// 判据不只是文案：真起一条 `ping -n 20`（约 19 秒）给它 1.5 秒超时，
    /// 然后断言这个 pid 不再运行——"超时返回了但进程还在跑"正是这条分支要防的事。
    #[cfg(windows)]
    #[test]
    fn test_timeout_kills_spawned_process() {
        let table = ToolCmdTable::new();
        let probe = table.clone();
        let handle = std::thread::spawn(move || {
            tauri::async_runtime::block_on(execute_tool_command(
                table,
                None,
                noop_sink(),
                sleep_cmd(20),
                String::new(),
                Some(Duration::from_millis(1500)),
                "run-timeout".to_string(),
            ))
        });
        // 必须在命令还跑着的时候取 pid：表项在它结束那一刻就被守卫摘掉了
        let pid = wait_for_pid(&probe, "run-timeout").expect("命令应当被拉起并登记 pid");

        let err = handle.join().expect("执行线程不应 panic").expect_err("超时应当返回错误");
        assert!(err.contains("命令执行超时"), "实际: {}", err);
        assert!(err.contains("已终止"), "必须如实报告是否终止，实际: {}", err);
        assert!(wait_gone(pid), "超时分支必须把进程真的杀掉 (pid={} 仍在运行)", pid);
    }

    // ── ④ kill_then 早退路径 ─────────────────────────────────────

    /// `kill_then` 早退：既终止回收子进程，也回收运行表项。
    ///
    /// 触发方式是"没接管 stdout"——生产里 `child.stdout.take()` 返回 None 就走这条分支。
    /// 原实现让 `child` 直接 drop：进程变成"存活但已从运行表摘除"，`stop_tool_command`
    /// 再也找不到它（进程树会一直跑下去）；表项不回收则让这个 run_id 永远停在"忙"。
    #[cfg(windows)]
    #[test]
    fn test_kill_then_early_exit_reaps_process_and_reclaims_table_entry() {
        let table = ToolCmdTable::new();
        let guard = table.reserve("run-early").expect("占位");
        let mut cmd = crate::core::process::build_command(&sleep_cmd(20));
        cmd.env("NoDefaultCurrentDirectoryInExePath", "1");
        let child = cmd
            .stdin(std::process::Stdio::null())
            // **故意不接管管道**：拿不到 stdout 就是那条早退路径
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("起子进程");
        let pid = child.id();
        guard.set_pid(pid);
        assert!(is_alive(pid), "子进程应当先真的起来");

        let err = run_tool_child(child, guard, None, noop_sink(), "run-early".to_string())
            .expect_err("拿不到管道时应当走 kill_then 早退");
        assert!(err.contains("无法获取 stdout"), "实际: {}", err);
        assert!(wait_gone(pid), "早退路径必须终止并回收子进程 (pid={} 仍在运行)", pid);
        assert!(
            table.peek("run-early").is_none(),
            "早退路径必须回收运行表项（否则这个 run_id 永远停在「已被占用」）"
        );
    }

    /// spawn 失败的 `?` 早退同样要回收表项。
    ///
    /// 用"不存在的工作目录"制造失败——这正是线上最常见的失败形态（服务的 cwd 被删/改名）。
    /// 不回收的话，用户改错一次，`run_id` 会永久停在"已被占用"，而他看到的只是"跑不起来"。
    #[test]
    fn test_spawn_failure_reclaims_table_entry() {
        let table = ToolCmdTable::new();
        let missing = std::env::temp_dir().join(format!("nexus-ut-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);

        let err = tauri::async_runtime::block_on(execute_tool_command(
            table.clone(),
            None,
            noop_sink(),
            "echo hi".to_string(),
            missing.to_string_lossy().to_string(),
            Some(Duration::from_secs(10)),
            "run-badcwd".to_string(),
        ))
        .expect_err("工作目录不存在时应当失败");
        assert!(err.contains("执行命令失败"), "实际: {}", err);
        assert!(table.peek("run-badcwd").is_none(), "失败路径必须回收运行表项");
        // 不只是"看不见了"：同一个 run_id 必须能再占上
        let again = table.reserve("run-badcwd").expect("失败后 run_id 应当可以重新使用");
        drop(again);
    }

    // ── 正常路径（顺带钉住 ARCH-25② 的注入点）─────────────────────

    /// 正常跑完：退出码、两流合并输出、以及**实时输出真的经注入的发送端发出去了**。
    #[cfg(windows)]
    #[test]
    fn test_execute_reports_exit_code_and_streams_output_through_sink() {
        let table = ToolCmdTable::new();
        let (sink, got) = recording_sink();
        let res = tauri::async_runtime::block_on(execute_tool_command(
            table.clone(),
            None,
            sink,
            "echo tool-cmd-out & echo tool-cmd-err 1>&2 & exit /b 7".to_string(),
            String::new(),
            Some(Duration::from_secs(30)),
            "run-ok".to_string(),
        ))
        .expect("命令应当执行完成");

        assert!(!res.success, "exit /b 7 不该被当成成功");
        assert_eq!(res.exit_code, Some(7), "退出码要原样带回来");
        assert!(res.output.contains("tool-cmd-out"), "stdout 要被收集：{:?}", res.output);
        assert!(res.output.contains("tool-cmd-err"), "stderr 要被收集：{:?}", res.output);

        // 发射线程独立判断"读完了且缓冲空了"才收尾，所以这里等它把最后一批送出来
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let lines = sink_lines(&got);
            let saw_out = lines.iter().any(|l| l.contains("tool-cmd-out"));
            let saw_err = lines.iter().any(|l| l.contains("tool-cmd-err"));
            if saw_out && saw_err {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "实时输出未在 5 秒内发出，实际收到: {:?}",
                lines
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // 事件里带的 run_id 必须是本次的（前端按它区分并发执行）
        assert!(
            got.lock().expect("sink 锁").iter().all(|b| b.run_id == "run-ok"),
            "批量事件必须带本次 run_id"
        );

        assert!(table.peek("run-ok").is_none(), "正常结束后运行表项必须回收");
    }

    /// 等构建输出的发射线程把最后一批送出来（它与读取线程异步收尾）
    fn wait_build_lines(got: &BuildLines, needle: &str) -> Vec<String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let lines = got.lock().expect("输出锁").clone();
            if lines.iter().any(|l| l.contains(needle)) {
                return lines;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "构建输出未在 5 秒内发出（等 {:?}），实际收到: {:?}",
                needle, lines
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 构建输出批次的记录缓冲（测试用）
    type BuildLines = Arc<std::sync::Mutex<Vec<String>>>;

    fn collect_build() -> (impl FnMut(Vec<ToolCommandLogLine>) + Send + 'static, BuildLines) {
        let got: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let got = Arc::clone(&got);
            move |batch: Vec<ToolCommandLogLine>| {
                let mut g = got.lock().expect("输出锁");
                for line in batch { g.push(line.data); }
            }
        };
        (sink, got)
    }

    /// 写一个临时 Node 脚本，返回 (命令, 工作目录)。
    ///
    /// 不用 `node -e "..."`：命令要经过 `cmd /C` 与 `sh -c` 两层解析，引号在 Windows
    /// 上会被转义成参数的一部分（实测 node 报 MODULE_NOT_FOUND）。改成"临时目录 + 文件名"：
    /// 两种 shell 下都是无引号的简单参数。
    fn node_command(name: &str, body: &str) -> (String, String) {
        let dir = std::env::temp_dir();
        let file = format!("nexus-build-test-{}-{}.js", std::process::id(), name);
        std::fs::write(dir.join(&file), body).expect("写测试脚本");
        (format!("node {}", file), dir.to_string_lossy().to_string())
    }

    /// 真跑一次构建命令：成功时收集输出且实时批次送达（重启前构建的成功路径）。
    #[test]
    fn test_run_build_process_success_streams_and_collects() {
        let (sink, got) = collect_build();
        let (cmd, cwd) = node_command("ok", "console.log('build-ok')");
        let res = run_build_process(
            &cmd, &cwd, "", 30, None, |_| {}, sink,
        ).expect("构建命令应当执行完成");
        assert!(res.success, "退出码 0 应判成功: {:?}", res.output);
        assert!(!res.timed_out);
        assert_eq!(res.exit_code, Some(0));
        assert!(res.output.contains("build-ok"), "完整输出要带回来: {:?}", res.output);
        let lines = wait_build_lines(&got, "build-ok");
        assert!(!lines.is_empty(), "实时输出批次必须发出，实际: {:?}", lines);
    }

    /// 构建失败：退出码与 stderr 都带回来（调用方据此保持服务停止并展示原因）。
    #[test]
    fn test_run_build_process_failure_reports_exit_code_and_output() {
        let (sink, _got) = collect_build();
        let (cmd, cwd) = node_command("fail", "console.error('build-boom'); process.exit(7)");
        let res = run_build_process(
            &cmd, &cwd, "", 30, None, |_| {}, sink,
        ).expect("构建命令本身应当执行完成（失败由结果表达）");
        assert!(!res.success);
        assert!(!res.timed_out);
        assert_eq!(res.exit_code, Some(7));
        assert!(res.output.contains("build-boom"), "stderr 要并入输出: {:?}", res.output);
        let tail = build_output_tail(&res.output);
        assert!(tail.contains("build-boom"), "失败尾部要带出错误: {:?}", tail);
    }

    /// 超时：终止进程并如实标记，报告里不能把它当成普通失败。
    #[test]
    fn test_run_build_process_timeout_kills_and_reports() {
        let (sink, _got) = collect_build();
        let started = std::time::Instant::now();
        let (cmd, cwd) = node_command("slow", "setTimeout(() => {}, 60000)");
        let res = run_build_process(
            &cmd, &cwd, "", 1, None, |_| {}, sink,
        ).expect("超时路径应返回结果而不是 Err");
        assert!(res.timed_out, "1 秒超时必须命中");
        assert!(!res.success);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "超时后必须真的结束子进程，耗时 {:?}",
            started.elapsed()
        );
    }

    /// 失败尾部有界：长输出只保留最后几十行，不让弹窗/MCP 返回被撑爆。
    #[test]
    fn test_build_output_tail_is_bounded() {
        let output: String = (0..200).map(|i| format!("line-{}", i)).collect::<Vec<_>>().join("\n");
        let tail = build_output_tail(&output);
        assert!(tail.contains("line-199"), "要保留最新的行");
        assert!(!tail.contains("line-0\n"), "旧行应被截掉");
        assert!(tail.lines().count() <= 41, "最多 40 行 + 省略提示: {}", tail.lines().count());
    }

    // ── 长命令"假失败"（2026-12-09 实测）────────────────────────────
    //
    // 现象：命令退出码 0，但 reader 线程卡在等 EOF（有后代进程继承了写端），
    // 旧实现让 join 超时以 `Err` 传播 → 整个命令被报成失败、整段输出丢失。

    /// 合并语义：按全局序号还原交错顺序；超时的流在末尾**标注**而不是报错。
    #[test]
    fn merge_stream_output_sorts_and_marks_timeout_without_failing() {
        let parts = vec![(3, "c".to_string()), (1, "a".to_string()), (2, "b".to_string())];
        assert_eq!(merge_stream_output(parts, &[]), "a\nb\nc", "正常路径不得改变既有输出");

        let out = merge_stream_output(vec![(1, "a".to_string())], &["stdout"]);
        assert!(out.starts_with("a\n…[输出可能不完整"), "必须在正文后标注: {:?}", out);
        assert!(out.contains("stdout"), "标注要说明是哪一路流: {:?}", out);

        // 一路行都没读到（reader 还没吐出任何行就超时）：只给标注，不能以空行开头
        let only_note = merge_stream_output(Vec::new(), &["stdout", "stderr"]);
        assert!(!only_note.starts_with('\n'), "没有正文时不得以空行开头: {:?}", only_note);
        assert!(only_note.contains("stdout / stderr"), "两路都要列出: {:?}", only_note);
    }

    /// reader 卡在等 EOF 时，**已经读到的行必须仍然拿得到**（这是旧实现丢输出的根因）。
    ///
    /// 用一个"读完数据就阻塞、直到测试放行才返回 EOF"的假管道复现真实形态：
    /// 行早已读完，线程只是退不出去。
    #[test]
    fn reader_timeout_keeps_collected_lines() {
        struct BlockingEof {
            data: Option<Vec<u8>>,
            release: std::sync::mpsc::Receiver<()>,
        }
        impl std::io::Read for BlockingEof {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(mut rest) = self.data.take() {
                    let n = rest.len().min(buf.len());
                    buf[..n].copy_from_slice(&rest[..n]);
                    rest.drain(..n);
                    if !rest.is_empty() {
                        self.data = Some(rest);
                    }
                    return Ok(n);
                }
                // 数据读完了，但写端没关：正是"后代进程仍持有管道"的形态
                let _ = self.release.recv();
                Ok(0)
            }
        }

        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let out = ToolCmdOutput {
            pending: Arc::new(std::sync::Mutex::new(Vec::new())),
            readers_alive: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            signal: Arc::new(crate::core::process::LogSignal::new()),
            seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let collected: CollectedLines = Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let handle = spawn_stream_reader(
            &out,
            "stdout",
            Box::new(BlockingEof { data: Some(b"hello\n".to_vec()), release: release_rx }),
            Arc::clone(&collected),
        )
        .expect("起读取线程");

        // 行必须在 EOF 之前就进收集槽（旧实现要等 join 返回值，永远等不到）
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let n = collected.lock().unwrap().len();
            if n > 0 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "行应当在 EOF 之前进入收集槽");
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(
            !wait_reader(handle, "测试 stdout", Duration::from_millis(100)),
            "写端未关闭时必须判为超时"
        );
        let lines = take_collected(&collected);
        assert_eq!(lines.len(), 1, "超时不能丢掉已读到的行: {:?}", lines);
        assert_eq!(lines[0].1, "hello");

        let _ = release_tx.send(());
    }

    /// 端到端：命令自己退出了、但后代仍占着管道 → **必须返回成功**（退出码 0 就是 0）。
    ///
    /// `start /b ping` 让 ping 继承 stdout/stderr 后 cmd 立刻退出，reader 等不到 EOF。
    /// 旧实现在这里返回 `Err("stdout 读取线程超时…")`，把成功的命令报成失败。
    /// 是否能清理掉后代取决于进程树快照，因此这里只断言"绝不误报失败"。
    #[cfg(windows)]
    #[test]
    fn command_leaving_pipe_holder_is_not_reported_as_failure() {
        let table = ToolCmdTable::new();
        let res = tauri::async_runtime::block_on(execute_tool_command(
            table,
            None,
            noop_sink(),
            "start /b ping -n 8 127.0.0.1 & exit /b 0".to_string(),
            String::new(),
            Some(Duration::from_secs(30)),
            "run-pipe-leak".to_string(),
        ))
        .expect("退出码 0 的命令不能因 reader 超时被报成失败");

        assert!(res.success, "退出码 0 必须是成功: {:?}", res);
        assert_eq!(res.exit_code, Some(0));
        // 若命中超时路径，输出里要带可读标注；未命中（后代被清掉）时也不该出现别的噪声
        if res.output.contains("输出可能不完整") {
            assert!(res.output.contains("读取线程超时"), "标注要说明原因: {:?}", res.output);
        }
    }
}
