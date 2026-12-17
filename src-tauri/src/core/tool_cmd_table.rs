//! 工具命令运行表（run_id → pid/启动时间）：AppState 持有的状态类型，原在 commands/process/tool_command.rs。
//! 移到 core 后 AppState 不再依赖 commands 层的类型；实现无 Tauri 依赖（纯内存表 + 进程启动时间）。

use std::sync::Arc;

/// 运行中的工具命令表项：pid + 进程启动时间。
///
/// 为什么要记启动时间：`stop_tool_command` 只知道 pid，而 pid 会被系统回收——
/// 命令结束与用户点「停止」之间若发生 pid 复用，就会杀掉一个完全无关的进程树。
/// 启动时间（毫秒）在进程存活期间不变，比对它即可确认"还是当初那个进程"。
#[derive(Clone, Copy)]
pub struct RunningToolCmd {
    pub(crate) pid: u32,
    /// 登记时的进程启动时间；取不到（权限/竞态）时为 None，此时退化为"只按 pid"
    pub(crate) started_at: Option<u64>,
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
    pub(crate) entries: Arc<std::sync::Mutex<std::collections::HashMap<String, RunningToolCmd>>>,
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
    pub(crate) fn reserve(&self, run_id: &str) -> Result<RunTableGuard, String> {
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
    pub(crate) fn peek(&self, run_id: &str) -> Option<RunningToolCmd> {
        self.entries.lock().ok().and_then(|m| m.get(run_id).copied())
    }

    /// 构建进程 spawn 后登记真实 pid。
    ///
    /// `reserve` 只占位（pid=0），`set_pid` 是 RunTableGuard 的私有路径；构建的 guard 在
    /// `build_and_start` / `restart` 的调用栈上，构建执行段拿不到它——但「停止」要按
    /// `build:<service_id>` 杀掉构建进程树，必须有人把 pid 写进表。找不到表项时 no-op
    /// （构建恰好已结束、guard 已回收）。
    pub(crate) fn set_pid_by_run_id(&self, run_id: &str, pid: u32) {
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
pub struct RunTableGuard {
    table: ToolCmdTable,
    run_id: String,
}

impl RunTableGuard {
    /// spawn 成功后补上真实 pid 与启动时间
    pub(crate) fn set_pid(&self, pid: u32) {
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


