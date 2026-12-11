use std::collections::VecDeque;
use std::time::Duration;
use tauri::{Emitter, Manager, State};
use serde::Serialize;
use crate::AppState;
use crate::core::health::HealthCheck;
use crate::core::process::LogLine;
use std::sync::Arc;

/// 工具命令默认执行超时（未配置 timeout_secs 时）：防止长驻命令（npm run dev 等）
/// 永久占用线程池。构建类长任务应在命令上配置 timeout_secs（如 1800）或 0（不限）
const TOOL_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// 工具命令输出最多保留的行数（对齐服务日志上限，防止超长输出撑爆 IPC payload 和前端渲染）
const TOOL_CMD_OUTPUT_MAX_LINES: usize = 2000;
/// 工具命令输出最多保留的**字节**数（PERF-31）。
///
/// 行数上限挡不住"2000 行 × 8KB 长行 ≈ 16MB"这种形状：这份结果要整体过 IPC 交给前端弹窗，
/// 16MB 字符串会在序列化、传输、渲染三处各付一次。与服务日志缓冲同口径（2MB）——
/// 两条上限量纲不同，缺一条就漏一种形状。
const TOOL_CMD_OUTPUT_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 工具命令待发行队列上限：消费端卡顿时 reader 仍会持续 push，必须有界。
/// 允许涨到 2× 再一次性丢旧的一半，避免每行都从队首删。
const TOOL_CMD_PENDING_MAX_LINES: usize = 4000;

/// 运行中的工具命令表项：pid + 进程启动时间。
///
/// 为什么要记启动时间：`stop_tool_command` 只知道 pid，而 pid 会被系统回收——
/// 命令结束与用户点「停止」之间若发生 pid 复用，就会杀掉一个完全无关的进程树。
/// 启动时间（毫秒）在进程存活期间不变，比对它即可确认"还是当初那个进程"。
#[derive(Clone, Copy)]
struct RunningToolCmd {
    pid: u32,
    /// 登记时的进程启动时间；取不到（权限/竞态）时为 None，此时退化为"只按 pid"
    started_at: Option<u64>,
}

/// 工具命令运行表（run_id → 进程信息）：供 `stop_tool_command` 按 run_id 终止进程树，
/// 也是超时兜底杀进程的 pid 来源。
///
/// **为什么是注入状态而不是进程全局 static（ARCH-25）**：原先这张表挂在
/// `OnceLock<Mutex<HashMap<…>>>` 上，于是命令体只能从"全进程唯一的那张表"取数，两个后果——
/// ① 同一测试二进制里的用例**共享同一张表**，互相干扰；② 命令签名里带着 `State<AppState>`
/// 与 `AppHandle`，测试根本构造不出来。而这条路径**每一段都有失败史**（`reserve` 的原子占位、
/// `kill_then` 的早退回收、超时分支的 pid 身份复核、`stop` 的 SEC-11 复核），四段全部零测试。
/// 改成由 `AppState` 持有、显式传给命令之后，测试可以各自建一张表直接驱动整条执行路径。
///
/// 内部用 `Arc` 是为了能克隆进 `spawn_blocking` 的 `'static` 闭包：`RunTableGuard` 必须在
/// 阻塞任务内部被 drop——表项的回收时机就是"命令跑完（或早退）"那一刻。
#[derive(Clone)]
pub struct ToolCmdTable {
    entries: Arc<std::sync::Mutex<std::collections::HashMap<String, RunningToolCmd>>>,
}

impl ToolCmdTable {
    pub fn new() -> Self {
        Self { entries: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())) }
    }

    /// 原子占位：在同一把锁内完成"查重 + 登记"，已存在即失败。
    ///
    /// 为什么要占位而不是 spawn 后再登记：原实现是 spawn **之前**查重、spawn **之后** insert，
    /// 两步之间隔着进程创建（毫秒级），两个并发请求带同一 run_id 时会双双通过查重，
    /// 后者覆盖前者的表项——先启动的那个进程从此失去终止句柄（`timeout_secs: 0` 的长构建
    /// 会一直跑到进程树自己结束）。
    fn reserve(&self, run_id: &str) -> Result<RunTableGuard, String> {
        let mut table = self.entries
            .lock()
            .map_err(|e| format!("工具命令运行表锁中毒: {}", e))?;
        if table.contains_key(run_id) {
            return Err(format!("run_id 已被占用: {}", run_id));
        }
        // pid=0 = 已占位、进程尚未启动；spawn 成功后由 set_pid 补上真实值
        table.insert(run_id.to_string(), RunningToolCmd { pid: 0, started_at: None });
        Ok(RunTableGuard { table: self.clone(), run_id: run_id.to_string() })
    }

    /// 读取运行表中的项（不移除）。超时分支只在阻塞任务真正结束前需要它，
    /// 表项的移除交给 RunTableGuard，避免"提前取走 pid → 任务结束时无项可清"
    fn peek(&self, run_id: &str) -> Option<RunningToolCmd> {
        self.entries.lock().ok().and_then(|m| m.get(run_id).copied())
    }

    /// 构建进程 spawn 后登记真实 pid。
    ///
    /// `reserve` 只占位（pid=0），`set_pid` 是 RunTableGuard 的私有路径；构建的 guard 在
    /// `build_and_start` / `restart` 的调用栈上，构建执行段拿不到它——但「停止」要按
    /// `build:<service_id>` 杀掉构建进程树，必须有人把 pid 写进表。找不到表项时 no-op
    /// （构建恰好已结束、guard 已回收）。
    fn set_pid_by_run_id(&self, run_id: &str, pid: u32) {
        if let Ok(mut table) = self.entries.lock() {
            if let Some(entry) = table.get_mut(run_id) {
                entry.pid = pid;
                entry.started_at = crate::core::process::process_start_time_millis(pid);
            }
        }
    }
}

/// 运行表生命周期守卫：正常结束、任一早退（`?`）、甚至 panic 都会移除本 run_id 的表项。
///
/// 原实现只在"正常结束"与"超时"两条路径清理，任何 `?` 早退（拿 stdout/stderr 失败、
/// 线程创建失败、wait 失败）都会留下 stale pid；而 `stop_tool_command` 取到 pid 后无存活校验
/// 直接 taskkill —— 过期 PID 一旦被系统回收就会误杀无关进程树。
struct RunTableGuard {
    table: ToolCmdTable,
    run_id: String,
}

impl RunTableGuard {
    /// spawn 成功后补上真实 pid 与启动时间
    fn set_pid(&self, pid: u32) {
        if let Ok(mut table) = self.table.entries.lock() {
            // 只在自己仍持有该键时写入（正常情况下必然如此）
            if let Some(entry) = table.get_mut(&self.run_id) {
                entry.pid = pid;
                entry.started_at = crate::core::process::process_start_time_millis(pid);
            }
        }
    }
}

impl Drop for RunTableGuard {
    fn drop(&mut self) {
        if let Ok(mut table) = self.table.entries.lock() {
            table.remove(&self.run_id);
        }
    }
}

/// 早退路径的统一收尾：终止并**回收**已 spawn 的子进程，然后返回该错误。
///
/// 为什么需要：`RunTableGuard` 只清运行表项，不负责进程生命周期。spawn 之后的
/// 任一 `?` 早退（取管道失败、读取线程创建失败）会让 `child` 直接 drop——
/// 进程变成"存活但已从运行表摘除"，`stop_tool_command` 再也找不到它。
/// 服务进程路径在同样失败时会 `kill_process_tree`，这里此前没有对应处理。
fn kill_then<T>(child: &mut std::process::Child, msg: String) -> Result<T, String> {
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
fn log_sink(app: &tauri::AppHandle) -> crate::core::process::LogSink {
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
fn tool_log_sink(app: &tauri::AppHandle) -> ToolCmdLogSink {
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
struct ToolCmdOutput {
    /// 待发行缓冲：两个读取线程共写、发射线程独取
    pending: Arc<std::sync::Mutex<Vec<ToolCommandLogLine>>>,
    /// 尚未结束的读取线程数：归零 = 不会再有新行
    readers_alive: Arc<std::sync::atomic::AtomicUsize>,
    /// 唤醒通道（PERF-25）：读取线程 push 后叫醒发射线程，空闲时它一次都不醒
    signal: Arc<crate::core::process::LogSignal>,
    /// 跨两个流的全局递增行号：结束时按它合并，还原 stdout/stderr 的真实交错顺序
    seq: Arc<std::sync::atomic::AtomicU64>,
}

/// 工具命令输出的一路流：reader 逐行读进这个槽，命令结束后按 seq 与另一路合并。
///
/// 为什么是共享槽而不是 `JoinHandle` 的返回值：reader 的循环要等 **EOF** 才退出，
/// 有后代进程继承了写端时它永远等不到——而那时行其实早就读完了。旧实现把结果放在
/// 返回值里，超时后这批行直接丢掉，还顺手把整个命令判成失败（假失败）。
type CollectedLines = Arc<std::sync::Mutex<VecDeque<(u64, String)>>>;

/// 一行读取线程：逐行入待发缓冲 + 进共享收集槽，供结束合并。
///
/// 只保留最新 `TOOL_CMD_OUTPUT_MAX_LINES` 行（全量收集在超长输出时撑爆 IPC payload）。
fn spawn_stream_reader(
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
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT name, command, cwd, project_id, env_vars, boot_enabled, boot_credential_mode, health_check, crash_restart, build_command, build_timeout_secs \
             FROM services WHERE id=?1",
            [service_id],
            |row| Ok(ServiceInfo {
                name: row.get("name")?,
                command: row.get("command")?,
                cwd: row.get("cwd")?,
                project_id: row.get("project_id")?,
                env_vars: row.get("env_vars")?,
                boot_enabled: row.get::<_, i32>("boot_enabled")? != 0,
                boot_credential_mode: row.get("boot_credential_mode")?,
                health_check: row.get("health_check")?,
                crash_restart: row.get::<_, i32>("crash_restart")? != 0,
                build_command: row.get("build_command")?,
                build_timeout_secs: row.get("build_timeout_secs")?,
            }),
        )
        .map_err(|e| format!("服务不存在: {}", e))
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
        Some(std::time::Instant::now() + Duration::from_secs(timeout_secs as u64))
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
pub async fn build_and_restart_service(app: tauri::AppHandle, service_id: String) -> Result<(), String> {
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
        return Err("服务在构建期间被停止，已取消构建与启动".into());
    }
    build_result?;
    // 构建输出已经写进日志缓冲，启动时保留它
    start_service_inner(app, service_id, true).await
}

/// 构建并启动（用于已停止的服务）：构建成功才启动；失败返回原因，不启动。
#[tauri::command]
pub async fn build_and_start_service(app: tauri::AppHandle, service_id: String) -> Result<(), String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    let info = {
        let state = app.state::<AppState>();
        get_service_info(&state.db, &service_id)?
    };
    if info.build_command.trim().is_empty() {
        return Err(format!("服务「{}」未配置重启前构建命令", info.name));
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
            ));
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
        return Err("服务在构建期间被停止，已取消构建与启动".into());
    }
    build_result?;
    // 构建输出已经写进日志缓冲，启动时保留它
    start_service_inner(app, service_id, true).await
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

/// 批量启动读取的服务列。抽成常量供测试直接用真实 schema 校验列名——
/// 列名写错只会在运行时报 "no such column"（用户点「全部启动」才炸）。
const PROJECT_START_SELECT: &str =
    "SELECT id, name, command, cwd, env_vars, open_port, boot_enabled, boot_credential_mode, \
     health_check, health_required, crash_restart \
     FROM services WHERE project_id=?1 AND enabled=1 ORDER BY sort_index";

struct ProjectStartRow {
    id: String,
    name: String,
    command: String,
    cwd: String,
    env_vars: String,
    open_port: i32,
    boot_enabled: bool,
    boot_credential_mode: String,
    health_check: String,
    health_required: bool,
    crash_restart: bool,
}

/// 批量启动时，本服务启动后是否要等它就绪再启动下一个。
///
/// 两个条件缺一不可：配置了就绪检查（None 没有可等的目标），且未关闭阻断开关。
/// 关闭阻断只影响「全部启动」的先后节奏；运行态判定与自动重启探测仍使用同一份检查。
fn waits_for_readiness(check: &crate::core::health::HealthCheck, health_required: bool) -> bool {
    health_required && !matches!(check, crate::core::health::HealthCheck::None)
}

/// 就绪检查等待：只对**配置了检查**的服务生效（None 立即返回，不改变原有启动语义）。
///
/// 等待在上限内轮询；进程提前退出立即失败，超时带上检查描述（TCP/日志关键字），
/// 让"卡在哪一项"能在启动结果里直接看到。
fn wait_for_health(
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

/// 项目批量启动的取消控制。
///
/// 背景：「全部启动」按序等待就绪可能持续数分钟（jp-console 这类上限 240 秒）。
/// 没有它时，一旦开始就无法中断——界面只能把「全部停止」禁用掉；即使调用停止，
/// 正在跑的启动循环也会把后面的服务继续拉起。
///
/// 语义：
/// - `begin`：每次批量启动领一个代次；同项目的旧代次从此视为已取消（防并发启动叠加）。
/// - `cancel`：标记**当前**代次取消（停止项目时先调它，再停进程）。
/// - `if_active`：把「本代次仍有效」的判定与 spawn 放在同一把锁里，
///   保证"停止之后不会再起新服务"没有竞态窗口。
/// - `finish`：只在当前记录仍属本代次时清理（不能误删被新启动取代后的记录）。
#[derive(Default)]
pub struct ProjectStartControl {
    next_run: std::sync::atomic::AtomicU64,
    active: std::sync::Mutex<std::collections::HashMap<String, StartRun>>,
}

struct StartRun {
    run: u64,
    cancelled: bool,
}

impl ProjectStartControl {
    pub fn begin(&self, project_id: &str) -> u64 {
        let run = self.next_run.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        self.lock_guard().insert(project_id.to_string(), StartRun { run, cancelled: false });
        run
    }

    pub fn cancel(&self, project_id: &str) {
        if let Some(state) = self.lock_guard().get_mut(project_id) {
            state.cancelled = true;
        }
    }

    pub fn can_continue(&self, project_id: &str, run: u64) -> bool {
        matches!(
            self.lock_guard().get(project_id),
            Some(s) if s.run == run && !s.cancelled
        )
    }

    /// 仅当本代次仍有效时执行 `f`；判定与执行在同一把锁内（见结构体说明）。
    pub fn if_active<T>(&self, project_id: &str, run: u64, f: impl FnOnce() -> T) -> Option<T> {
        let map = self.lock_guard();
        match map.get(project_id) {
            Some(s) if s.run == run && !s.cancelled => Some(f()),
            _ => None,
        }
    }

    pub fn finish(&self, project_id: &str, run: u64) {
        let mut map = self.lock_guard();
        if matches!(map.get(project_id), Some(s) if s.run == run) {
            map.remove(project_id);
        }
    }

    fn lock_guard(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, StartRun>> {
        // 锁中毒时继续用内部数据：取消标记是尽力而为的控制面，不该因一次 panic 失效
        self.active.lock().unwrap_or_else(|e| e.into_inner())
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
        let services = state.db.with_conn(|conn| {
            let mut stmt = conn.prepare(PROJECT_START_SELECT)
                .map_err(|e| format!("查询项目服务列表失败: {}", e))?;
            let rows = stmt.query_map([&project_id], |row| {
                Ok(ProjectStartRow {
                    id: row.get("id")?,
                    name: row.get("name")?,
                    command: row.get("command")?,
                    cwd: row.get("cwd")?,
                    env_vars: row.get("env_vars")?,
                    open_port: row.get("open_port")?,
                    boot_enabled: row.get::<_, i32>("boot_enabled")? != 0,
                    boot_credential_mode: row.get("boot_credential_mode")?,
                    health_check: row.get("health_check")?,
                    health_required: row.get::<_, i32>("health_required")? != 0,
                    crash_restart: row.get::<_, i32>("crash_restart")? != 0,
                })
            }).map_err(|e| format!("读取项目服务数据失败: {}", e))?;
            let mut svcs = Vec::new();
            for r in rows { svcs.push(r.map_err(|e| format!("解析项目服务数据失败: {}", e))?); }
            Ok::<_, String>(svcs)
        })?;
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
        // 进程 key 为 service_id，需查出项目下所有服务 id 逐个停止
        let ids: Vec<String> = state.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM services WHERE project_id=?1")
                .map_err(|e| format!("查询项目服务失败: {}", e))?;
            let rows = stmt.query_map([&project_id], |row| row.get::<_, String>(0))
                .map_err(|e| format!("读取项目服务失败: {}", e))?;
            let mut ids = Vec::new();
            for r in rows { ids.push(r.map_err(|e| format!("解析项目服务失败: {}", e))?); }
            Ok::<_, String>(ids)
        })?;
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
        let ports_by_pid = crate::core::ports::listening_ports_by_pid();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let mut running: Vec<RunningService> = details.into_iter()
            .map(|d| {
                let mut pids = d.pids.clone();
                for root in &d.pids {
                    pids.extend(crate::core::winproc::descendants(*root, &proc_snapshot));
                }
                pids.sort_unstable();
                pids.dedup();
                let elapsed_ms = now_ms.saturating_sub(d.started_at);
                // 懒探测：只有配置了对应检查才会真的连 TCP / 扫日志；已经通过的不再重复探测
                let phase = if d.health_ready {
                    "ready"
                } else {
                    let tcp_ok = || match &d.health_check {
                        HealthCheck::Tcp { host, port, .. } => crate::core::health::tcp_ready_with_timeout(
                            host, *port, Duration::from_millis(300),
                        ),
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
                    pids.extend(crate::core::winproc::descendants(pid, &proc_snapshot));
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
fn should_notify_failure(f: &crate::core::process::FailedService) -> bool {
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
fn notify_new_failures(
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

fn auto_restart_tick(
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

fn execute_auto_restart(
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

fn report_auto_restart_give_up(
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

fn emit_auto_restart_notice(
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

/// 启动前检查端口冲突：优先用配置的 open_port；未配置时用该服务上次实际监听的端口。
///
/// 返回 None = 没有冲突（可以放心启动）。返回 Some 时前端展示占用进程，并给
/// 「结束占用进程 / 仍然尝试 / 打开占用者目录」三个处置。
///
/// 为什么放在后端算：open_port 在库里、上次监听端口在 ProcessManager 内存里，
/// 前端拿不到一致的结果；而端口表与进程快照也都在后端。
#[tauri::command]
pub async fn check_service_start_conflict(
    app: tauri::AppHandle,
    service_id: String,
) -> Result<Option<crate::core::ports::PortConflict>, String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 已在本地运行：不报端口冲突（端口就是它自己的），让 start 走原有的
        // "已在运行中"提示，避免用户把正在工作的自己当成占用者杀掉
        if state.process_mgr.is_running(&service_id) {
            return Ok(None);
        }
        // 开机启动器拥有它时同理：start 会路由到启动器或返回"已由启动器运行"的
        // 明确提示；不能把它自己拉起的进程当成占用者
        if crate::commands::boot::live_boot_service(&service_id).is_some() {
            return Ok(None);
        }
        let open_port: i32 = state.db.with_conn(|conn| {
            conn.query_row("SELECT open_port FROM services WHERE id=?1", [&service_id], |r| r.get(0))
                .map_err(|e| format!("服务不存在或读取端口失败: {}", e))
        })?;
        let candidates: Vec<u16> = if open_port > 0 {
            vec![open_port as u16]
        } else {
            // 未配置打开端口：用最近一次实际监听的端口（内存记录，停止后保留）
            state.process_mgr.last_ports(&service_id)
        };
        for port in candidates {
            if let Some(conflict) = crate::core::ports::conflict_of(port) {
                log::info!(
                    "[nexus] 启动前端口冲突: service={}, port={}, occupants={:?}",
                    service_id, port,
                    conflict.occupants.iter().map(|o| (o.pid, o.name.as_str())).collect::<Vec<_>>()
                );
                return Ok(Some(conflict));
            }
        }
        Ok(None)
    }).await.map_err(|e| format!("检查端口占用任务失败: {}", e))?
}

/// 结束占用指定端口的进程。
///
/// **安全边界**：
/// - 只允许结束"当前确实在监听该端口"的进程（调用时复核，防 PID 复用时误杀无辜）；
/// - 拒绝 Nexus 自身与 PID 0/≤4 的系统进程；
/// - 终止动作本身就是用户在前端确认过的（原生确认弹窗），不是静默后台行为。
///
/// 杀完会等端口真正释放（最多 1.5s）再返回：taskkill 返回不等于内核已回收监听 socket，
/// 立即启动新服务仍可能撞上同一个端口。
#[tauri::command]
pub async fn kill_port_occupant(port: u16, pid: u32) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        if port == 0 {
            return Err("端口不能为 0".into());
        }
        if pid <= 4 {
            return Err(format!("PID {} 是系统进程，不能结束", pid));
        }
        if pid == std::process::id() {
            return Err("不能结束 Nexus 自身".into());
        }
        let port_owned_by = |port: u16, pid: u32| {
            crate::core::ports::listening_ports_by_pid()
                .get(&pid)
                .map(|ports| ports.contains(&port))
                .unwrap_or(false)
        };
        // 复核：从"检查冲突"到"用户点结束"之间，占用者可能已经退出、PID 也可能被复用。
        // 已不再监听 = 用户的目的已经达成（幂等成功），**绝不能**按 pid 去杀一个
        // 可能已被系统复用的无关进程。
        if !port_owned_by(port, pid) {
            log::info!("[nexus] 端口 {} 的占用进程 PID {} 已不再监听，跳过结束", port, pid);
            return Ok(());
        }
        // **先持有进程句柄再杀**：句柄存在期间进程对象不会被回收、PID 不会被系统复用。
        // 只按快照里的 PID 去 taskkill，存在"复核通过 → 进程退出 → PID 被复用"的竞态，
        // 那时杀掉的会是一棵无关进程树。打不开句柄（受保护/无权限）就不杀，交回用户处理。
        let _pin = match crate::core::winproc::OwnedProcess::open(pid) {
            Some(pin) => pin,
            None => {
                if port_owned_by(port, pid) {
                    return Err(format!(
                        "无法打开占用进程 PID {}（可能受保护或无权限），请手动结束它",
                        pid
                    ));
                }
                return Ok(());
            }
        };
        // 持有句柄后再复核一次（开句柄前它仍可能在退出）
        if !port_owned_by(port, pid) {
            return Ok(());
        }
        if let Err(e) = crate::core::process::kill_process_tree(pid) {
            // kill 失败但进程已经自己退出 = 目标已达成；仍占着端口才报错
            if port_owned_by(port, pid) {
                return Err(format!("结束占用进程失败: {}", e));
            }
        }
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(50));
            if !port_owned_by(port, pid) {
                log::info!("[nexus] 已结束端口占用进程: port={}, pid={}", port, pid);
                return Ok(());
            }
        }
        Err(format!("进程已结束，但端口 {} 仍被占用（可能被其它进程接管）", port))
    }).await.map_err(|e| format!("结束占用进程任务失败: {}", e))?
}

/// 在资源管理器中定位端口占用者的可执行文件。
///
/// 为什么参数是 (port, pid) 而不是路径：占用者的路径由**后端**从进程句柄解析，
/// 前端传路径会绕过文件白名单（占用者在项目外，`open_in_explorer` 本来就会被拒）。
/// 复核 (port, pid) 关系后只打开"确实在监听该端口"的那个进程，不接受任意路径。
#[tauri::command]
pub fn open_port_occupant(port: u16, pid: u32) -> Result<(), String> {
    if port == 0 || pid == 0 {
        return Err("端口或进程 ID 无效".into());
    }
    let owns = crate::core::ports::listening_ports_by_pid()
        .get(&pid)
        .map(|ports| ports.contains(&port))
        .unwrap_or(false);
    if !owns {
        return Err(format!("PID {} 已不再监听端口 {}，请重新检查", pid, port));
    }
    // 同 kill：先持有句柄钉住进程对象，避免"复核后 PID 被复用"时定位到另一个程序
    let _pin = crate::core::winproc::OwnedProcess::open(pid)
        .ok_or_else(|| format!("无法打开占用进程 PID {}（权限不足或进程已退出）", pid))?;
    // 句柄期间 PID 不会被复用，但进程可能刚刚退出——再确认一次端口归属
    let still_owns = crate::core::ports::listening_ports_by_pid()
        .get(&pid)
        .map(|ports| ports.contains(&port))
        .unwrap_or(false);
    if !still_owns {
        return Err(format!("PID {} 已不再监听端口 {}，请重新检查", pid, port));
    }
    let path = crate::core::winproc::process_image_path(pid)
        .ok_or_else(|| format!("拿不到 PID {} 的可执行文件路径（权限不足或进程已退出）", pid))?;
    log::info!("[nexus] 定位端口占用者: port={}, pid={}, exe={}", port, pid, path);
    crate::commands::editor::reveal_in_file_manager(std::path::Path::new(&path))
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

    // 获取服务信息和工具命令
    let (service_name, _command, cwd, project_id, tool_commands_json) = state.db.with_conn(|conn| {
        conn.query_row(
            "SELECT name, command, cwd, project_id, tool_commands FROM services WHERE id=?1",
            [&service_id],
            |row| Ok((
                row.get::<_, String>("name")?,
                row.get::<_, String>("command")?,
                row.get::<_, String>("cwd")?,
                row.get::<_, String>("project_id")?,
                row.get::<_, String>("tool_commands")?,
            )),
        )
        .map_err(|e| format!("服务不存在: {}", e))
    })?;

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
                        .unwrap_or(true);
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
fn run_tool_child(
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
const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// 有界等待 reader 线程结束；返回 `false` = 超时（调用方只标注"输出可能不完整"）。
///
/// `JoinHandle::join` 没有超时；子进程把管道继承给后台进程时 reader 永远等不到 EOF。
/// 超时后放弃等待（Drop 句柄即 detach），至少不把阻塞池线程一起拖死。
///
/// 这里**绝不能**返回 `Err` 让调用方用 `?` 传播——命令的退出码在那之前就拿到了，
/// 把它当命令失败会产生"退出码 0 却报失败"的假失败（2026-12-09 实测：cargo/maven
/// 类命令退出后仍有后代占着管道，工具命令与构建都被误报失败）。
fn wait_reader(handle: std::thread::JoinHandle<()>, what: &str, timeout: Duration) -> bool {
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
fn take_collected(buf: &CollectedLines) -> Vec<(u64, String)> {
    let mut guard = match buf.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.drain(..).collect()
}

/// 结束合并：按全局序号还原本流交错顺序；有流超时时在末尾明确标注输出可能不完整。
///
/// 标注而不是报错——命令本身已经成功，用户需要知道的是"这几行可能不齐"，不是"命令失败"。
fn merge_stream_output(mut parts: Vec<(u64, String)>, timed_out_streams: &[&str]) -> String {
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
    stop_tool_command_inner(&state.tool_cmds, &run_id)
}

/// 停止的核心逻辑（与命令分开：命令签名带 `State`，测试构造不出来）
fn stop_tool_command_inner(table: &ToolCmdTable, run_id: &str) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut stmt = conn.prepare(PROJECT_START_SELECT).expect("列清单必须与 schema 一致");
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
