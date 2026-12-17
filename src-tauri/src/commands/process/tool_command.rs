//! 工具命令执行：`ToolCmdTable`（运行表 + 代际复核）、流式输出、超时/停止、
//! `run_tool_command` / `stop_tool_command` 及 `ToolCommandResult` 等 DTO。
//! 从 commands/process.rs 拆出（审计 ARCH：单文件 3150 行）。
use super::*;

/// 工具命令默认执行超时（未配置 timeout_secs 时）：防止长驻命令（npm run dev 等）
/// 永久占用线程池。构建类长任务应在命令上配置 timeout_secs（如 1800）或 0（不限）
pub(super) const TOOL_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// 工具命令输出最多保留的行数（对齐服务日志上限，防止超长输出撑爆 IPC payload 和前端渲染）
pub(super) const TOOL_CMD_OUTPUT_MAX_LINES: usize = 2000;
/// 工具命令输出最多保留的**字节**数（PERF-31）。
///
/// 行数上限挡不住"2000 行 × 8KB 长行 ≈ 16MB"这种形状：这份结果要整体过 IPC 交给前端弹窗，
/// 16MB 字符串会在序列化、传输、渲染三处各付一次。与服务日志缓冲同口径（2MB）——
/// 两条上限量纲不同，缺一条就漏一种形状。
pub(super) const TOOL_CMD_OUTPUT_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 工具命令待发行队列上限：消费端卡顿时 reader 仍会持续 push，必须有界。
/// 允许涨到 2× 再一次性丢旧的一半，避免每行都从队首删。
pub(super) const TOOL_CMD_PENDING_MAX_LINES: usize = 4000;

// 运行表状态类型已移到 core::tool_cmd_table（AppState 不再依赖 commands 类型）；这里再导出，
// 既有 `commands::process::ToolCmdTable` 路径与测试的 `use super::*` 照常可用。
pub use crate::core::tool_cmd_table::{RunTableGuard, ToolCmdTable};

/// 早退路径的统一收尾：终止并**回收**已 spawn 的子进程，然后返回该错误。
///
/// 为什么需要：`RunTableGuard` 只清运行表项，不负责进程生命周期。spawn 之后的
/// 任一 `?` 早退（取管道失败、读取线程创建失败）会让 `child` 直接 drop——
/// 进程变成"存活但已从运行表摘除"，`stop_tool_command` 再也找不到它。
/// 服务进程路径在同样失败时会 `kill_process_tree`，这里此前没有对应处理。
pub(super) fn kill_then<T>(child: &mut std::process::Child, msg: String) -> Result<T, String> {
    crate::core::process::kill_and_reap(child, Duration::from_millis(2000));
    Err(msg)
}

/// 工具命令子进程要加入的 Job Object 句柄。
///
/// 起别名只为让执行器在两个平台上**签名一致**：`core::job_object` 是 Windows 专有模块，
/// 直接写 `Arc<JobObject>` 会让非 Windows 构建连函数签名都写不出来（`job_arc` 本身也是
/// `#[cfg(windows)]`），而执行器体里没有平台分支——只有 `assign_child` 那一步是 Windows 的。
#[cfg(windows)]
pub(crate) type JobHandle = Arc<crate::core::job_object::JobObject>;
#[cfg(not(windows))]
pub(crate) type JobHandle = ();

/// 日志批量事件的发送端：把 core 的回调接到 Tauri 事件总线上（ARCH-14 的装配点）。
///
/// `core::process` 不再知道 Tauri 的存在——它只收一个"把这一批发出去"的闭包；
/// 发给谁、发失败怎么办，由这一层决定。
pub(super) fn log_sink(app: &tauri::AppHandle) -> crate::core::process::LogSink {
    let app = app.clone();
    Arc::new(move |payload| {
        // 发送失败必须留痕：前端若尚未注册监听（或窗口已销毁），日志会静默消失，
        // 用户看到的是"日志面板空着"，而控制台一条线索都没有
        if let Err(e) = app.emit("service-log-batch", payload) {
            log::warn!("[nexus] 服务日志批量事件发送失败（前端可能尚未注册监听）: {}", e);
        }
    })
}

/// 工具命令实时输出的发送端（ARCH-25②）——`core::process::LogSink` 的**反向那一半**。
///
/// 服务日志那条路径早就不认 Tauri 了（`core/process.rs` 只收一个闭包），而工具命令这条
/// 一直直接拿着 `AppHandle`：于是执行器**结构上不可测**——测试起不来一个 `AppHandle`，
/// 而"输出到底发出去了没有"恰恰是这条路径的一部分。换成注入一个发送端之后，
/// 测试可以塞一个记录用的 sink，直接断言"哪几行、什么时候发出去的"。
pub(crate) type ToolCmdLogSink = Arc<dyn Fn(ToolCommandLogBatchPayload) + Send + Sync>;

/// 把工具命令输出的批量事件接到 Tauri 事件总线上（生产侧的装配点，与 `log_sink` 同形）
pub(super) fn tool_log_sink(app: &tauri::AppHandle) -> ToolCmdLogSink {
    let app = app.clone();
    Arc::new(move |payload| {
        // 发送失败必须留痕（CQ-29）：前端若尚未注册监听（或窗口已销毁），工具命令弹窗的
        // **实时流式输出**会静默消失，而它在界面上只有"没有输出"这一种表现，
        // 排查时没有任何线索
        if let Err(e) = app.emit("tool-command-log-batch", payload) {
            log::warn!("[nexus] 工具命令日志批量事件发送失败（前端可能尚未注册监听）: {}", e);
        }
    })
}

/// 工具命令输出的共享通道：两个读取线程写入，一个发射线程取走。
///
/// 从 `run_tool_command` 里提出来（CQ-13：该函数原为 183 行 / 9 层嵌套）——
/// 这组 Arc 以前是闭包捕获的，于是"读取线程怎么建""发射线程怎么建"都嵌在命令体里，
/// 抽成结构体后两者都成了模块级函数，命令体只剩流程本身。
pub(super) struct ToolCmdOutput {
    /// 待发行缓冲：两个读取线程共写、发射线程独取
    pub(super) pending: Arc<std::sync::Mutex<Vec<ToolCommandLogLine>>>,
    /// 尚未结束的读取线程数：归零 = 不会再有新行
    pub(super) readers_alive: Arc<std::sync::atomic::AtomicUsize>,
    /// 唤醒通道（PERF-25）：读取线程 push 后叫醒发射线程，空闲时它一次都不醒
    pub(super) signal: Arc<crate::core::process::LogSignal>,
    /// 跨两个流的全局递增行号：结束时按它合并，还原 stdout/stderr 的真实交错顺序
    pub(super) seq: Arc<std::sync::atomic::AtomicU64>,
}

/// 工具命令输出的一路流：reader 逐行读进这个槽，命令结束后按 seq 与另一路合并。
///
/// 为什么是共享槽而不是 `JoinHandle` 的返回值：reader 的循环要等 **EOF** 才退出，
/// 有后代进程继承了写端时它永远等不到——而那时行其实早就读完了。旧实现把结果放在
/// 返回值里，超时后这批行直接丢掉，还顺手把整个命令判成失败（假失败）。
pub(super) type CollectedLines = Arc<std::sync::Mutex<VecDeque<(u64, String)>>>;

/// 一行读取线程：逐行入待发缓冲 + 进共享收集槽，供结束合并。
///
/// 只保留最新 `TOOL_CMD_OUTPUT_MAX_LINES` 行（全量收集在超长输出时撑爆 IPC payload）。
pub(super) fn spawn_stream_reader(
    out: &ToolCmdOutput,
    stream: &'static str,
    pipe: Box<dyn std::io::Read + Send>,
    collected_out: CollectedLines,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let seq = Arc::clone(&out.seq);
    let pending = Arc::clone(&out.pending);
    let alive = Arc::clone(&out.readers_alive);
    let signal = Arc::clone(&out.signal);
    std::thread::Builder::new()
        .name(format!("nexus-toolcmd-{stream}"))
        .spawn(move || {
            let reader = std::io::BufReader::new(pipe);
            // 已驻留字节数：增量维护，别每行重算（服务日志缓冲那边同样处理）
            let mut collected_bytes = 0usize;
            let mut pending_trimmed = false;
            // 有界行读取：`BufRead::lines()` 会把整行先读进 String，单行 GB 级
            // （base64 / 单行 JSON）足以打满内存；`read_log_lines` 与文件日志同一口径。
            for line in crate::core::logtext::read_log_lines(reader) {
                let line = crate::core::process::truncate_line(line, 8192);
                let n = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // 只入队不 emit：由发射线程按 50ms 批量发（锁中毒也继续发，
                // 缓冲只是输出通道，不该因别的线程 panic 就吞掉已产生的行）
                let mut p = match pending.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                p.push(ToolCommandLogLine { stream: stream.into(), data: line.clone() });
                if p.len() > TOOL_CMD_PENDING_MAX_LINES * 2 {
                    let drop = p.len() - TOOL_CMD_PENDING_MAX_LINES;
                    p.drain(..drop);
                    if !pending_trimmed {
                        pending_trimmed = true;
                        log::warn!(
                            "[nexus] 工具命令 {} 输出待发队列积压，丢弃最旧 {} 行",
                            stream, drop
                        );
                    }
                }
                drop(p);
                // 与 ServiceLog 的 reader 同口径：**释放缓冲锁之后**再唤醒（锁序见 LogSignal）
                signal.notify();
                // 收集槽只供"命令结束后合并输出"：裁剪口径与待发队列一致（留最新）
                {
                    let mut collected = match collected_out.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    if collected.len() >= TOOL_CMD_OUTPUT_MAX_LINES {
                        if let Some((_, old)) = collected.pop_front() {
                            collected_bytes -= old.len();
                        }
                    }
                    collected_bytes += line.len();
                    collected.push_back((n, line));
                    // 字节上限（PERF-31）：从头部丢到不超上限，保留最新——与服务日志缓冲同一套
                    while collected_bytes > TOOL_CMD_OUTPUT_MAX_BYTES {
                        let Some((_, old)) = collected.pop_front() else { break };
                        collected_bytes -= old.len();
                    }
                }
            }
            // 递减必须在所有 push 之后（发射线程的收尾判据依赖这个顺序）
            alive.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        })
}

/// 工具命令执行结果（output 为 stdout/stderr 按时间序合并，与 cmd 终端展示一致）
///
/// `Debug` 是给测试用的：`expect_err` 要求 `Ok` 那侧可打印，否则失败时只能看到一句
/// "应当出错"——而这条路径的失败恰恰常常是"本该报错却成功了"
#[derive(Debug, Serialize)]
pub struct ToolCommandResult {
    pub success: bool,
    pub output: String,
    pub exit_code: Option<i32>,
}

/// 工具命令输出的单行（批量事件的元素）
#[derive(Clone, Serialize)]
pub struct ToolCommandLogLine {
    pub stream: String,
    pub data: String,
}

// 切批 trait 定义在 core（批量发射器不认识 IPC DTO）；实现放在这里，
// 避免 `core` 反向依赖 `commands`。trait 本身是 crate 可见。
impl crate::core::logpipe::LogChunkItem for ToolCommandLogLine {
    fn byte_len(&self) -> usize { self.data.len() }
}

/// 工具命令实时输出事件 payload（run_id 用于前端区分并发执行）
///
/// **批量而非逐行**（PERF-11）：一次 `emit` 的完整链路是 serde_json 序列化 → 拼 JS 脚本串
/// → `EventLoopProxy` 跨线程 → 主线程 `ExecuteScript`。逐行发时 5000 行的构建输出 =
/// 5000 次主线程脚本执行；这里与服务日志（`core/process.rs`）同口径按 50ms 一批摊平，
/// IPC 次数从 O(行数) 降到 O(20/s)。前端本就有的 50ms 合帧只合并了 store 写入，
/// 一行都省不掉 IPC——那一半补在这里。
#[derive(Clone, Serialize)]
pub struct ToolCommandLogBatchPayload {
    pub run_id: String,
    pub lines: Vec<ToolCommandLogLine>,
}

/// 执行工具命令（流式输出 + 结束返回完整结果）
///
/// - 输出逐行经 `ToolCmdLogSink` 发到 `tool-command-log-batch` 事件（run_id 区分），前端实时展示
/// - 命令结束后一次性返回完整 stdout/stderr（与事件内容等价，兜底保证完整）
/// - 同步命令在主线程执行会阻塞所有 IPC，改为异步 + spawn_blocking 隔离线程
///
/// 本命令只负责"从库里取出要跑什么"；执行本身在 `execute_tool_command`（可测）
#[tauri::command]
pub async fn run_tool_command(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
    service_id: String,
    command_id: String,
    run_id: String,
) -> Result<ToolCommandResult, String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    if command_id.trim().is_empty() { return Err("命令ID不能为空".into()); }
    if run_id.trim().is_empty() { return Err("run_id 不能为空".into()); }

    // 获取服务信息和工具命令（仓储读取，SQL 在 database::services）
    let info = state.db.service_tool_info(&service_id)?;
    let (service_name, cwd, project_id, tool_commands_json) =
        (info.name, info.cwd, info.project_id, info.tool_commands);

    // 解析工具命令列表
    let tool_commands: Vec<crate::models::ToolCommand> = serde_json::from_str(&tool_commands_json)
        .map_err(|e| format!("解析工具命令失败: {}", e))?;

    // 查找指定的工具命令
    let tool_cmd = tool_commands.iter()
        .find(|tc| tc.id == command_id)
        .ok_or_else(|| format!("工具命令不存在: {}", command_id))?
        .clone();

    log::info!("[nexus] 执行工具命令: {}:{} -> {} (cmd={:?}, cwd={:?})",
        project_id, service_name, tool_cmd.name, crate::core::process::mask_command(&tool_cmd.command), cwd);

    // 超时按命令配置：缺省 60s（防长驻命令挂死）；0 = 不限制（长构建）；正数 = 该秒数。
    // 超时/手动停止都走 kill_process_tree（见 execute_tool_command / stop_tool_command）
    let timeout = match tool_cmd.timeout_secs {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
        None => Some(TOOL_COMMAND_TIMEOUT),
    };
    // Job Object 句柄：工具命令子进程也必须加入共享清理域，否则应用被强杀/崩溃时
    // 长构建（timeout_secs=0/1800）会继续占用端口与 CPU（标准 §2.11：Windows 上所有子进程入 Job）
    #[cfg(windows)]
    let job = state.process_mgr.job_arc();
    #[cfg(not(windows))]
    let job: Option<JobHandle> = None;

    execute_tool_command(
        state.tool_cmds.clone(),
        job,
        tool_log_sink(&app_handle),
        tool_cmd.command,
        cwd,
        timeout,
        run_id,
    ).await
}

/// 工具命令的执行核心（ARCH-25：把不可测的四样东西变成参数）。
///
/// 与 Tauri 命令分开的理由：命令签名带 `State<AppState>` / `AppHandle`，测试构造不出来——
/// 而这条路径恰恰有四段失败史（原子占位 / 早退回收 / 超时 pid 复核 / SEC-11 复核），
/// 此前一段测试都没有。这里把**运行表、Job 句柄、输出发送端**全部注入，
/// 命令体只剩"从库里取出要跑什么"。
///
/// 参数刚好 7 个（clippy 的门槛），再要加东西应当先想"它是不是该并入既有参数"。
pub(crate) async fn execute_tool_command(
    table: ToolCmdTable,
    job: Option<JobHandle>,
    log_sink: ToolCmdLogSink,
    cmd_str: String,
    cwd: String,
    timeout: Option<Duration>,
    run_id: String,
) -> Result<ToolCommandResult, String> {
    // run_id 是运行表的 key：占用检查与登记必须原子完成（见 ToolCmdTable::reserve）——
    // 原来"先查重、spawn 后再 insert"中间隔着进程创建，同 run_id 并发时后者会覆盖前者
    let run_guard = table.reserve(&run_id)?;

    // 在线程池中执行命令，避免阻塞主线程（长命令如 npm run build 会冻结整个 UI）
    // 输出由双线程逐行读取并交给 sink（前端实时展示），主线程只等进程退出拿退出码
    let run_id_exec = run_id.clone(); // 闭包 move 用；外层 run_id 保留给超时/清理分支
    let exec = async {
        tauri::async_runtime::spawn_blocking(move || {
            let mut cmd = crate::core::process::build_command(&cmd_str);
            if !cwd.is_empty() {
                cmd.current_dir(&cwd);
            }
            let child = cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| format!("执行命令失败: {}", e))?;
            // 登记 pid 与启动时间（stop_tool_command / 超时兜底据此按 run_id 终止进程树）
            run_guard.set_pid(child.id());
            // 守卫随 child 一起进 run_tool_child：它任意返回路径（含 `?` 早退）都会清理表项
            run_tool_child(child, run_guard, job, log_sink, run_id_exec)
        }).await.map_err(|e| format!("命令执行任务失败: {}", e))?
    };
    // 可选超时：None（配置 0）= 不限制，等待命令自然结束
    let result = match timeout {
        Some(d) => tokio::time::timeout(d, exec).await,
        None => Ok(exec.await),
    };
    let result = match result {
        Ok(inner) => inner?,
        Err(_) => {
            // 超时：终止命令进程树，避免后台残留（已发到前端的那部分输出仍保留）。
            // pid 取自运行表（spawn 成功即登记）；若命令仍在阻塞池排队（尚未 spawn，
            // 表里是 pid=0 的占位）则取不到可杀目标——命令随后仍会照常启动（无法拦截），
            // 如实告知而非谎报"已终止"
            let pid = table.peek(&run_id).map(|e| e.pid).filter(|p| *p != 0);
            let secs = timeout.map(|d| d.as_secs()).unwrap_or(0);
            return match pid {
                Some(p) => {
                    // 与 stop_tool_command 同口径：pid 身份复核后再杀，避免 pid 复用误杀
                    let identity_ok = table.peek(&run_id)
                        .and_then(|e| e.started_at)
                        .map(|t| crate::core::process::process_start_time_millis(p) == Some(t))
                        // 审计：记录不到启动时间（spawn 后立即退出/查询失败）时不能当成"身份一致"——
                        // 此时 pid 可能已被系统复用，按身份不明保守处理，宁可少杀不误杀
                        .unwrap_or(false);
                    if identity_ok {
                        // 终止失败必须说出来（CQ-25）：杀不掉时命令仍在跑，而这句话里写着
                        // "已终止"——只报成功就是撒谎。原实现把 taskkill 的错误吞在 core 里
                        let kill_note = match crate::core::process::kill_process_tree(p) {
                            Ok(()) => String::new(),
                            Err(e) => format!("（终止失败：{}）", e),
                        };
                        Err(format!(
                            "命令执行超时（{} 秒），已终止{}。长构建类命令请在工具命令上配置更长的超时（或 0 = 不限制）",
                            secs, kill_note
                        ))
                    } else {
                        Err(format!("命令执行超时（{} 秒），且 pid {} 已被系统复用——未执行终止，请检查是否有残留进程", secs, p))
                    }
                }
                None => Err(format!("命令执行超时（{} 秒），且未能取得进程 ID——命令可能仍在启动队列中，请留意是否残留运行", secs)),
            };
        }
    };
    // 正常结束：运行表由 RunTableGuard 在阻塞任务返回时清理（此处不再手动 remove）

    let (status, output) = result;
    Ok(ToolCommandResult {
        success: status.success(),
        output,
        exit_code: status.code(),
    })
}

/// spawn 之后的收尾段：纳管 → 接管两个管道 → 起读取/发射线程 → 等退出 → 按序号合并输出。
///
/// 从命令闭包里抽出来（ARCH-25）有两个理由：
/// ① 闭包只剩"起进程"一件事，读取/发射这一大段与它无关；
/// ② **`kill_then` 那条早退路径终于可达**——测试传一个没接管管道的 child 就能走到它。
///    而那条路径正是历史 bug 的现场：`child` 直接 drop → 进程"存活但已从运行表摘除"，
///    `stop_tool_command` 再也找不到它（进程树会一直跑下去）。
///
/// `run_guard` 由本函数持有到返回为止：表项的回收时机就是"命令跑完（或早退）"这一刻。
pub(super) fn run_tool_child(
    mut child: std::process::Child,
    run_guard: RunTableGuard,
    job: Option<JobHandle>,
    log_sink: ToolCmdLogSink,
    run_id: String,
) -> Result<(std::process::ExitStatus, String), String> {
    #[cfg(windows)]
    if let Some(job) = &job {
        if let Err(e) = job.assign_child(&child) {
            log::warn!("[nexus] 工具命令进程未纳入 Job Object（Nexus 异常退出时可能残留）: {}", e);
        }
    }
    #[cfg(not(windows))]
    let _ = &job;
    // 守卫**绝不能**提前 drop：它一 drop 表项就没了，超时/停止分支再也取不到 pid。
    // 下划线前缀只表示"不直接使用"，绑定仍然活到函数结束
    let _guard = run_guard;

    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => return kill_then(&mut child, "无法获取 stdout".to_string()),
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => return kill_then(&mut child, "无法获取 stderr".to_string()),
    };

    // stdout/stderr 各起一个读取线程：逐行入待发缓冲 + 收集 (序号, 行)
    // 序号为全局递增计数，结束时按序号合并，还原两流的真实交错顺序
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
        Err(e) => return kill_then(&mut child, format!("创建 stdout 读取线程失败: {}", e)),
    };
    let stderr_handle = match spawn_stream_reader(
        &out,
        "stderr",
        Box::new(stderr),
        Arc::clone(&stderr_collected),
    ) {
        Ok(h) => h,
        Err(e) => return kill_then(&mut child, format!("创建 stderr 读取线程失败: {}", e)),
    };

    // 批量发射线程（两个读取线程都起好后再起，避免失败路径留下孤儿线程）。
    // 与服务日志共用 `core::process::spawn_log_flush_thread`——两条通道的突发形态
    // 相同，且"最后一批不能丢"的不变式只该有一份实现（含测试）。
    let flush_run_id = run_id.clone();
    let flush_started = crate::core::process::spawn_log_flush_thread(
        format!("nexus-toolcmd-flush-{}", run_id),
        Arc::clone(&out.pending),
        Arc::clone(&out.readers_alive),
        Arc::clone(&out.signal),
        move |batch| log_sink(ToolCommandLogBatchPayload {
            run_id: flush_run_id.clone(),
            lines: batch,
        }),
    );
    if let Err(e) = flush_started {
        // 发射线程起不来 = 实时输出丢失（最终结果仍由返回值兜底）
        return kill_then(&mut child, format!("创建输出发射线程失败: {}", e));
    }

    let status = child.wait().map_err(|e| format!("等待命令退出失败: {}", e))?;
    // 先给正常命令一个短窗口把管道读干净（绝大多数命令这里就 EOF 了）。
    // 若 reader 仍未结束，说明有后代进程继承了 stdout/stderr 写端——结束这些后代，
    // 管道关闭后 reader 才能退出；否则线程会永久阻塞（调用方已不再被 join 卡死，
    // 但线程/句柄仍会持续累积）。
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
                "[nexus] 工具命令 {} 已退出，但输出管道仍被占用；已清理 {} 个后代进程",
                run_id, killed
            );
        }
    }
    // 退出码已经拿到了：reader 超时只说明"有后代仍持有管道"，**不能**把命令判成失败。
    // 已读到的行在共享槽里（reader 是读完才卡在等 EOF 上的），照常返回并注明可能不完整。
    let mut timed_out_streams: Vec<&str> = Vec::new();
    if !wait_reader(stdout_handle, "stdout", READER_JOIN_TIMEOUT) {
        timed_out_streams.push("stdout");
    }
    if !wait_reader(stderr_handle, "stderr", READER_JOIN_TIMEOUT) {
        timed_out_streams.push("stderr");
    }
    let mut all: Vec<(u64, String)> = take_collected(&stdout_collected);
    all.extend(take_collected(&stderr_collected));
    let output = merge_stream_output(all, &timed_out_streams);
    Ok((status, output))
}

/// reader 线程收尾的等待上限（超时只记警告，不算命令失败）
pub(super) const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// 有界等待 reader 线程结束；返回 `false` = 超时（调用方只标注"输出可能不完整"）。
///
/// `JoinHandle::join` 没有超时；子进程把管道继承给后台进程时 reader 永远等不到 EOF。
/// 超时后放弃等待（Drop 句柄即 detach），至少不把阻塞池线程一起拖死。
///
/// 这里**绝不能**返回 `Err` 让调用方用 `?` 传播——命令的退出码在那之前就拿到了，
/// 把它当命令失败会产生"退出码 0 却报失败"的假失败（2026-12-09 实测：cargo/maven
/// 类命令退出后仍有后代占着管道，工具命令与构建都被误报失败）。
pub(super) fn wait_reader(handle: std::thread::JoinHandle<()>, what: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            log::warn!(
                "[nexus] {} 读取线程未在 {:?} 内退出（有后代进程仍持有管道），输出可能不完整",
                what, timeout
            );
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Err(e) = handle.join() {
        log::warn!("[nexus] {} 读取线程异常退出: {:?}", what, e);
    }
    true
}

/// 取走一路流已读到的行（reader 超时也照样取得到：见 `CollectedLines` 的说明）。
pub(super) fn take_collected(buf: &CollectedLines) -> Vec<(u64, String)> {
    let mut guard = match buf.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.drain(..).collect()
}

/// 结束合并：按全局序号还原本流交错顺序；有流超时时在末尾明确标注输出可能不完整。
///
/// 标注而不是报错——命令本身已经成功，用户需要知道的是"这几行可能不齐"，不是"命令失败"。
pub(super) fn merge_stream_output(mut parts: Vec<(u64, String)>, timed_out_streams: &[&str]) -> String {
    parts.sort_by_key(|(n, _)| *n);
    let mut output = parts.into_iter().map(|(_, l)| l).collect::<Vec<_>>().join("\n");
    if !timed_out_streams.is_empty() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!(
            "…[输出可能不完整：{} 读取线程超时（有后代进程仍持有管道）]",
            timed_out_streams.join(" / ")
        ));
    }
    output
}

/// 停止正在执行的工具命令（按 run_id 终止其进程树）。
/// 前端结果弹窗「停止」按钮调用；命令随后会以退出码正常返回（success=false）
#[tauri::command]
pub async fn stop_tool_command(state: State<'_, AppState>, run_id: String) -> Result<(), String> {
    // 审计：kill_process_tree 内部轮询等待最长 10s，不能在 tokio worker 上同步跑
    let table = state.tool_cmds.clone();
    tauri::async_runtime::spawn_blocking(move || stop_tool_command_inner(&table, &run_id))
        .await
        .map_err(|e| format!("停止工具命令任务失败: {}", e))?
}

/// 停止的核心逻辑（与命令分开：命令签名带 `State`，测试构造不出来）
pub(super) fn stop_tool_command_inner(table: &ToolCmdTable, run_id: &str) -> Result<(), String> {
    if run_id.trim().is_empty() {
        return Err("run_id 不能为空".into());
    }
    let entry = table.peek(run_id).ok_or_else(|| "命令未在运行（可能已结束）".to_string())?;
    if entry.pid == 0 {
        return Err("命令正在启动中，请稍后再停止".into());
    }
    // pid 身份复核（SEC-11）：登记过启动时间就必须一致——不一致说明这个 pid 已被系统
    // 回收给别的进程，此时 taskkill 会杀掉无关进程树；查不到启动时间（进程已退出）同样不杀
    if let Some(started_at) = entry.started_at {
        match crate::core::process::process_start_time_millis(entry.pid) {
            Some(now) if now == started_at => {}
            Some(_) => {
                return Err(format!(
                    "命令已结束且 pid {} 已被系统复用，已放弃终止（避免误杀无关进程）",
                    entry.pid
                ));
            }
            None => return Err("命令已结束（进程不存在）".into()),
        }
    }
    log::info!("[nexus] 停止工具命令 run_id={} pid={}", run_id, entry.pid);
    // 杀掉失败要上报（CQ-25）：调用方按成败决定提示什么，而"点了停止但命令还在跑"
    // 此前会被报成成功——用户只能看着输出继续涨
    crate::core::process::kill_process_tree(entry.pid)
        .map_err(|e| format!("终止命令进程失败 (pid={}): {}", entry.pid, e))
}
