//! AI 助手命令层
//!
//! 会话模型：**每个项目（cwd）一个 dsh web 会话**，多项目可同时运行；切项目只换视图，
//! 不打断别的项目正在跑的会话（`AppState.ai: HashMap<cwd, AiSession>`）。
//! 打开面板 → ai_start(cwd)；该 cwd 的会话存活时幂等复用，已死则重启。
//! 竞态防护：每个 cwd 一个启动代数（`AppState.ai_epochs`），启动完成入库前复查代数，
//! 期间该 cwd 被 stop / 更新的 start 取代则终止自己，杜绝幽灵进程。
//! 运行时级操作（升级 / 安装 / 卸载 / 切换运行时）走 `stop_all_sessions()` 停掉全部。
//!
//! 前端采用 pull 模型（invoke 返回值即状态），不推送事件。

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_shell::ShellExt;

use crate::AppState;
use crate::core::ai::{AiSession, AiTimeouts};

/// 等待 dsh web 输出启动 URL 的超时（集中定义见 core/ai.rs 的 AiTimeouts）
const START_TIMEOUT: Duration = AiTimeouts::WEB_START;

/// `ai_start` 失败时的**错误码前缀**（`<码>::<人话>`）。
///
/// 为什么用前缀而不是结构化错误：Tauri 命令的 `Result<T, E>` 里 E 的形态受前端 `catch`
/// 的既有写法约束，改动要动全部调用点的错误处理；而面板真正需要区分的只有"该给哪个按钮"
/// 这一件事——运行时没准备（给「准备运行时」）还是装了跑不起来（给「重新安装」）。
pub const ERR_RUNTIME_MISSING: &str = "ai_runtime_missing";
pub const ERR_RUNTIME_BROKEN: &str = "ai_runtime_broken";

/// MCP 工具服务状态（AI 操作能力）。
///
/// `enabled=false` 不阻塞聊天（dsh 照常起），但界面必须能说出"为什么没有工具"。
#[derive(Clone, Serialize)]
pub struct AiMcpStatus {
    pub enabled: bool,
    /// 不可用原因（enabled=false 时展示；正常运行时为 None）
    pub error: Option<String>,
}

/// 会话状态快照（按项目 cwd 查询；cwd 省略时取任一在跑的会话，兼容旧调用）
#[derive(Clone, Serialize)]
pub struct AiStatus {
    pub running: bool,
    /// 子 WebView 导航目标（host 已规范为 localhost，见 core::ai）
    pub url: Option<String>,
    pub pid: Option<u32>,
    pub cwd: Option<String>,
    /// 私有运行时的状态（未运行时现场探测；把"没装"与"装了跑不动"分开）
    pub runtime: crate::core::ai::DshProbe,
    /// 本次会话的 MCP 工具服务（只读工具/日志；v1 不含写操作）
    pub mcp: AiMcpStatus,
}

/// 组装某个 cwd 的状态快照（不持锁调用 dsh 检测）
fn snapshot_for(state: &AppState, cwd: Option<&str>) -> AiStatus {
    let key = crate::core::ai::cwd_key(cwd);
    let (running, url, pid, actual_cwd, mcp_enabled) = match state.ai.lock() {
        Ok(mut h) => match h.get_mut(&key) {
            Some(s) => {
                // alive() 现场探测子进程（try_wait）：只看槽里有没有会话，
                // 会把已崩溃的 dsh 一直报成"运行中"（前端永远显示会话态）
                let alive = s.alive();
                if !alive {
                    log::warn!("[ai] 会话进程已退出（pid={}），状态将报告为未运行", s.pid);
                }
                (alive, Some(s.url.clone()), Some(s.pid), s.cwd.clone(), s.mcp.is_some())
            }
            None => (false, None, None, None, false),
        },
        Err(e) => {
            log::error!("[ai] 状态锁中毒: {}", e);
            (false, None, None, None, false)
        }
    };
    // Job Object 句柄在这里取一次传给 `core::ai`（ARCH-19）：`core` 不再认识 AppState
    let runtime = if running {
        running_runtime()
    } else {
        crate::core::ai::probe_dsh(state.process_mgr.job_arc().as_deref())
    };
    let mcp = mcp_status_for(state, &key, running && mcp_enabled);
    AiStatus { running, url, pid, cwd: actual_cwd, runtime, mcp }
}

/// MCP 工具服务状态：可用时不带历史错误，不可用时把原因交给界面。
fn mcp_status_for(state: &AppState, key: &str, enabled: bool) -> AiMcpStatus {
    let error = state.mcp_error.lock().ok().and_then(|g| g.get(key).cloned());
    AiMcpStatus {
        enabled,
        error: if enabled { None } else { error },
    }
}

/// 会话在跑时的运行时状态：**必然就绪**（否则压根起不来），且不去实跑探测——
/// 那是一整次进程启动，而 `snapshot` 会被前端的状态轮询反复调到。
fn running_runtime() -> crate::core::ai::DshProbe {
    let rt = crate::core::runtime::resolve();
    crate::core::ai::DshProbe {
        ready: true,
        source: rt.as_ref().map(|r| r.source),
        node_version: rt.and_then(|r| (!r.node_version.is_empty()).then_some(r.node_version)),
        version: None,
        problem: None,
    }
}

/// 任一在跑会话的 cwd（旧 `ai_status()` 无参调用的兼容口径）。
fn any_running_cwd(state: &AppState) -> Option<String> {
    let mut h = state.ai.lock().ok()?;
    for s in h.values_mut() {
        if s.alive() {
            return s.cwd.clone();
        }
    }
    None
}

/// 查询会话状态。`cwd` 省略：返回任一在跑会话的快照（兼容旧调用）；给出：该项目的会话。
#[tauri::command]
pub async fn ai_status(app: AppHandle, cwd: Option<String>) -> Result<AiStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let target = match cwd {
            Some(c) => Some(c),
            None => any_running_cwd(&state),
        };
        Ok::<AiStatus, String>(snapshot_for(&state, target.as_deref()))
    }).await.map_err(|e| format!("查询 AI 会话状态任务失败: {}", e))?
}

/// 「切换 AI 会话」入口用：列出当前所有在跑会话的 cwd。
///
/// 为什么不能只靠前端 `runtimes`：前端重载（HMR / WebView2 渲染进程重启）后内存状态清空，
/// 而后端 dsh 会话仍在跑——不查一次本接口，切换列表会漏掉没访问过的后台项目。
#[derive(Clone, Serialize)]
pub struct AiRunningSession {
    pub cwd: Option<String>,
}

#[tauri::command]
pub async fn ai_sessions(app: AppHandle) -> Result<Vec<AiRunningSession>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut h = state
            .ai
            .lock()
            .map_err(|e| format!("获取 AI 会话锁失败: {}", e))?;
        let mut out = Vec::new();
        for s in h.values_mut() {
            // 只报活着的：已退出但没被清理的槽位不该出现在「开着」的列表里
            if s.alive() {
                out.push(AiRunningSession { cwd: s.cwd.clone() });
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| format!("查询 AI 会话列表任务失败: {}", e))?
}

/// 每个 cwd 的启动代数：+1 并返回新值。同一 cwd 的 start/stop 用它取消在途启动
/// （不同 cwd 互不影响——多项目会话可以同时启动）。
fn bump_epoch(state: &AppState, key: &str) -> Result<u64, String> {
    let mut g = state
        .ai_epochs
        .lock()
        .map_err(|e| format!("获取 AI 代数锁失败: {}", e))?;
    let slot = g.entry(key.to_string()).or_insert(0);
    *slot += 1;
    Ok(*slot)
}

fn epoch_of(state: &AppState, key: &str) -> Result<u64, String> {
    let g = state
        .ai_epochs
        .lock()
        .map_err(|e| format!("获取 AI 代数锁失败: {}", e))?;
    Ok(g.get(key).copied().unwrap_or(0))
}

/// 清理某个 cwd 的会话元数据（MCP 错误、注入槽位）——停止/重启时调用。
fn clear_session_meta(state: &AppState, key: &str) {
    if let Ok(mut g) = state.mcp_error.lock() {
        g.remove(key);
    }
    if let Ok(mut g) = state.ai_injection.lock() {
        g.remove(key);
    }
}

/// 启动（或按需重启）**某个项目**的 dsh web 会话。cwd：会话工作目录（也是会话池的键）；
/// name：项目显示名（注册 dsh workspace 标题用，使 GUI 工作区名与 Nexus 项目列表一致）。
///
/// 多项目多会话：每个 cwd 各有一个 dsh 进程与 MCP 服务。启动/停止只作用于该 cwd，
/// 不打断其它项目正在进行的会话；同一 cwd 幂等复用（存活即返回），已死则重启。
#[tauri::command]
pub async fn ai_start(app: AppHandle, cwd: Option<String>, name: Option<String>) -> Result<AiStatus, crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || -> Result<AiStatus, crate::error::AppError> {
        let state = app.state::<AppState>();
        let cwd_norm: Option<String> = cwd.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let name_norm: Option<String> = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let key = crate::core::ai::cwd_key(cwd_norm.as_deref());

        // 目录不存在时提前失败：否则 dsh 在无效工作目录里启动，报错信息指向不明
        if let Some(dir) = cwd_norm.as_deref() {
            if !std::path::Path::new(dir).is_dir() {
                return Err(format!("项目目录不存在: {}", dir).into());
            }
            // 会话工作目录 = dsh agent 的工作目录（它有文件与命令工具），必须限定在已登记
            // 项目目录内：否则一次 invoke('ai_start',{cwd:'C:\\'}) 就能在任意目录起一个
            // 能读写文件、能执行命令的会话，绕过文件白名单（见 commands/paths.rs 的"配置路径收口"）
            state.paths.ensure_project_dir_allowed(&state.db, dir, "AI 会话工作目录")?;
        }

        // AI 规则：数据库是唯一事实源，启动 dsh 前同步到它的用户全局指令文件
        // （$DSH_HOME/AGENTS.md 的管理块）。失败不阻塞会话，但错误会落库并在设置页可见。
        if let Err(e) = crate::commands::ai_rules::sync_now(&state.db) {
            log::warn!("[ai] 同步 AI 规则到 dsh 失败: {}", e);
        }

        // 代数必须在**慢操作之前**取（按 cwd）：runtime.probe / workspace bump / spawn 都可能
        // 耗时数秒，期间用户完全可能点停止。按 cwd 的代数保证别的项目的 start/stop 不会
        // 取消本次启动——多项目会话可以同时启动。
        let gen = bump_epoch(&state, &key)?;

        // Job Object 句柄取一次，供本函数里所有 `core::ai` 调用共用（ARCH-19）
        let job = state.process_mgr.job_arc();

        // 运行时没准备好 / 装好了但跑不起来：**快速失败并说清是哪一种**。
        // （原注释：判据只看退出码会把"什么都不干但 exit 0"认成可用；"没装"和"装了跑不起"
        // 给同一句文案，用户照着重装仍然不行。）
        let Some(runtime) = crate::core::runtime::resolve() else {
            // 只给一句话的摘要："要下载什么、为什么、之后会怎样"由界面的错误卡负责展开
            return Err(format!("{}::还没准备过，点下面的按钮下载一次即可。", ERR_RUNTIME_MISSING).into());
        };
        if let Err(e) = runtime.probe(job.as_deref()) {
            log::error!("[ai] 运行时实测不通过: {}", e);
            return Err(format!("{}::{}", ERR_RUNTIME_BROKEN, e).into());
        }

        // 幂等（按 cwd）：该项目的会话活着 → 复用；已死 / 没有 → 取走旧槽，稍后停掉并重启。
        // 别的项目的会话**不动**（多项目可同时运行；切项目不打断执行中的会话）。
        let mut prev: Option<AiSession> = None;
        let mut reuse = false;
        {
            let mut h = state.ai.lock().map_err(|e| format!("获取 AI 会话锁失败: {}", e))?;
            let alive = match h.get_mut(&key) {
                Some(s) => s.alive(),
                None => false,
            };
            if alive {
                reuse = true;
            } else if let Some(old) = h.remove(&key) {
                prev = Some(old);
            }
        }
        if reuse {
            // 等待锁/探测期间可能已被 stop 或更新的 start 取代：不要返回一个
            // 马上就要被杀掉的会话状态。
            if epoch_of(&state, &key)? != gen {
                return Err(crate::error::AppError::new("ai_cancelled", "已取消：会话被更新的请求取代"));
            }
            return Ok(snapshot_for(&state, cwd_norm.as_deref()));
        }
        if let Some(old) = prev.as_ref() {
            log::info!("[ai] 会话进程已退出或需要重启，停止旧会话 (pid={})", old.pid);
        }
        // 旧会话已取走：它的「上一轮自检」不再属于当前会话，清掉（新会话 start_session 会重挂）
        if let Ok(mut injection) = state.ai_injection.lock() {
            injection.remove(&key);
        }
        // 本次是不是"同一个项目、上一个进程已死"的重启。
        // **只有这种情况**可以跳过"会话文件已经够新鲜"的重写（上一次 bump 的就是它）；
        // 第一次启动 / 别的项目首次启动都必须 bump，否则 dsh 会按最近活动选错 workspace。
        let restarting_same_project = prev.is_some();

        if let Some(mut old) = prev {
            old.stop();
            // old 在此作用域结束时 drop，其 McpHandle 一并取消服务、删除旧 patch
        }

        // MCP 工具服务：先起服务再起 dsh（patch 里要写本会话的端口/token）。
        // 启动失败**不阻塞**聊天：记录原因给界面，dsh 以无工具形态继续启动。
        let mcp_handle = match crate::mcp::start_session(&app, cwd_norm.as_deref()) {
            Ok(h) => {
                if let Ok(mut g) = state.mcp_error.lock() {
                    g.remove(&key);
                }
                Some(h)
            }
            Err(e) => {
                log::warn!("[mcp] 本次 AI 会话没有工具能力: {}", e);
                if let Ok(mut g) = state.mcp_error.lock() {
                    g.insert(key.clone(), e);
                }
                None
            }
        };
        let patch_path = mcp_handle.as_ref().map(|h| h.patch_path().to_path_buf());

        // 让 dsh GUI 启动时选中本项目：注册 workspace（title=项目名）+ bump 本项目会话活动
        // 时间（recentWorkspace 按会话时间选最近）。尽力而为：失败不阻塞启动。
        // 多项目并存时 workspace.json 是共享文件——写入仍在本函数内串行（core::ai 的锁），
        // 但运行中的别的 dsh host 若写回自己的状态可能覆盖（已知风险，见分析）。
        if let Some(dir) = cwd_norm.as_deref() {
            crate::core::ai::ensure_workspace_active(dir, name_norm.as_deref(), restarting_same_project);
        }

        let mut session = match crate::core::ai::spawn_dsh_web(
            &runtime,
            job.as_deref(),
            cwd_norm.as_deref(),
            START_TIMEOUT,
            patch_path.as_deref(),
        ) {
            Ok(s) => s,
            Err(e) => {
                log::error!("[ai] 启动 dsh web 失败: {}", e);
                // mcp_handle 随本次 return drop：服务与 patch 文件一起回收
                return Err(e.into());
            }
        };
        // 服务与 dsh 同生命周期（见 AiSession::mcp 的说明）
        session.mcp = mcp_handle;

        // 入库前复查代数（按 cwd）：期间该 cwd 有 stop/新 start → 终止本次进程防幽灵
        let mut pending = Some(session);
        // 被本次入库顶掉的同 cwd 旧会话（并发启动）：必须在**锁外** stop
        let mut displaced: Option<AiSession> = None;
        {
            let mut h = state.ai.lock().map_err(|e| format!("获取 AI 会话锁失败: {}", e))?;
            if epoch_of(&state, &key)? == gen {
                // 槽里可能已有**同 cwd 并发启动的会话**（更晚的 gen 正在启动，本 gen 已过期才算
                // displaced；这里 insert 返回值按 map 语义把旧实例交出来，锁外 stop 防幽灵）。
                if let Some(new_session) = pending.take() {
                    displaced = h.insert(key.clone(), new_session);
                }
            }
        }
        if let Some(mut old) = displaced {
            log::warn!("[ai] 同项目会话槽被覆盖，终止被取代的 dsh (pid={})", old.pid);
            old.stop();
        }
        if let Some(mut abandoned) = pending {
            log::warn!("[ai] 启动被更新的请求取代，终止本次 dsh (pid={})", abandoned.pid);
            abandoned.stop();
            return Err(crate::error::AppError::new("ai_cancelled", "已取消：会话被更新的请求取代"));
        }

        let status = snapshot_for(&state, cwd_norm.as_deref());
        log::info!("[ai] dsh web 就绪 (pid={})", status.pid.unwrap_or(0));
        Ok(status)
    }).await.map_err(|e| format!("启动 AI 会话任务失败: {}", e))?
}

/// 停止**所有** AI 会话：升级 / 安装 / 卸载 / 切换运行时前必须调用（Windows 文件锁）；
/// 也用于兼容旧的 `ai_stop()` 无参调用。
fn stop_all_sessions(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    // 所有在途启动（含尚未落槽的）代数 +1 → 它们入库复查时发现被取代会自杀
    if let Ok(mut g) = state.ai_epochs.lock() {
        for v in g.values_mut() {
            *v += 1;
        }
    }
    let old: Vec<AiSession> = {
        let mut h = state.ai.lock().map_err(|e| format!("获取 AI 会话锁失败: {}", e))?;
        h.drain().map(|(_, s)| s).collect()
    };
    for mut s in old {
        log::info!("[ai] 停止会话 (pid={})", s.pid);
        s.stop();
        // s 在此结束生命周期：McpHandle::drop 取消工具服务并删除 patch 文件
    }
    if let Ok(mut g) = state.mcp_error.lock() {
        g.clear();
    }
    if let Ok(mut g) = state.ai_injection.lock() {
        g.clear();
    }
    // 通知前端：全部会话已停 → 清空各项目的运行态镜像（否则切回别的项目会先闪一串旧 URL）
    let _ = app.emit("ai-sessions-reset", ());
    Ok(())
}

/// 停止**某一个项目**的会话（ai_stop）：只动该 cwd，别的项目的会话继续跑。
fn stop_session_for(app: &AppHandle, cwd: Option<&str>) -> Result<(), String> {
    let state = app.state::<AppState>();
    let key = crate::core::ai::cwd_key(cwd);
    bump_epoch(&state, &key)?; // 使该 cwd 的在途启动自杀
    let old = {
        let mut h = state.ai.lock().map_err(|e| format!("获取 AI 会话锁失败: {}", e))?;
        h.remove(&key)
    };
    if let Some(mut s) = old {
        log::info!("[ai] 停止会话 (pid={})", s.pid);
        s.stop();
    }
    clear_session_meta(&state, &key);
    Ok(())
}

/// 停止会话。`cwd` 给出 = 只停该项目的会话（别的项目继续跑）；省略 = 停全部（兼容旧调用）。
#[tauri::command]
pub async fn ai_stop(app: AppHandle, cwd: Option<String>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        match cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => stop_session_for(&app, Some(c)),
            None => stop_all_sessions(&app),
        }
    })
    .await
    .map_err(|e| format!("停止 AI 会话任务失败: {}", e))?
}

/// 「本轮注入」查看入口：返回当前项目下一轮会注入给 AI 的全文 + 规则版本概要。
///
/// 与 `/ai/knowledge` 同源（同一个 `compose_injected_context`）：现场摘要 + 上一轮自检 +
/// 知识目录。用于排查「AI 怎么没看到 / 理解错」。
#[tauri::command]
pub async fn get_ai_injection_preview(
    app: AppHandle,
    project_id: String,
) -> Result<crate::mcp::AiInjectionPreview, String> {
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    crate::mcp::build_injection_preview(&app, project_id.trim()).await
}

/// dsh 版本信息（面板「检查更新」）
#[derive(Clone, Serialize)]
pub struct DshVersionInfo {
    /// dsh CLI 是否已安装（未安装时 current 为 None）
    pub dsh_found: bool,
    /// 当前生效的运行时代码来自哪里（None = 还没准备运行时）
    ///
    /// 升级只会把新版装进 Nexus 自带目录；手动指定那份优先于它——界面必须知道
    /// 这一点，否则会给出一个"升级成功但版本没变"的假按钮。
    pub source: Option<crate::core::runtime::RuntimeSource>,
    /// 本地安装版本（dsh --version 解析）
    pub current: Option<String>,
    /// npm registry 最新稳定版
    pub latest: Option<String>,
    /// latest > current（两者都可得时才为 true）
    pub outdated: bool,
}

/// 读并校验用户在「设置 > AI 运行时」里配置的 npm 源。
///
/// **只给 Nexus 自带运行时用**：手动指定那份是用户自己的环境，沿用其 `~/.npmrc`
/// （不替用户覆盖他自己的 registry 选择）。
fn configured_npm_registry(db: &crate::database::Database) -> Result<String, String> {
    let raw = crate::commands::layout::read_layout_value(
        db,
        crate::commands::layout::KEY_NPM_REGISTRY,
    )?;
    crate::core::runtime::normalize_npm_registry(raw.as_deref())
}

/// 检查 dsh 更新：本地版本 + npm 最新版（联网，失败返回错误供前端提示）
#[tauri::command]
pub async fn ai_check_update(app: AppHandle) -> Result<DshVersionInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let job = state.process_mgr.job_arc();
        let Some(rt) = crate::core::runtime::resolve() else {
            // 运行时都没准备：无需联网查，UI 直接给「准备运行时」入口
            return Ok(DshVersionInfo {
                dsh_found: false,
                source: None,
                current: None,
                latest: None,
                outdated: false,
            });
        };
        // 自带运行时走设置里的源；手动那份沿用用户自己的 npm 配置
        let registry = if rt.source == crate::core::runtime::RuntimeSource::Private {
            Some(configured_npm_registry(&state.db).map_err(|e| {
                format!("npm 源设置不合法，请到「设置 > AI 运行时」修正：{}", e)
            })?)
        } else {
            None
        };
        let current = crate::core::ai::query_dsh_version(&rt, job.as_deref());
        let latest = crate::core::ai::query_dsh_latest(&rt, job.as_deref(), registry.as_deref())?;
        let outdated = current.as_ref()
            .map(|c| crate::core::ai::version_cmp(c, &latest) == Some(std::cmp::Ordering::Less))
            .unwrap_or(false);
        Ok(DshVersionInfo {
            dsh_found: true,
            source: Some(rt.source),
            current,
            latest: Some(latest),
            outdated,
        })
    })
    .await
    .map_err(|e| format!("检查 dsh 更新任务失败: {}", e))?
}

/// 升级/安装 dsh 到最新版。先停当前会话（Windows 文件锁，npm 无法覆盖运行中文件）。
///
/// 走**私有运行时自己的 npm**、装进**私有目录**，并**装完实跑一次确认**
/// （原因见 `core::runtime::install_or_upgrade_dsh`）。
#[tauri::command]
pub async fn ai_upgrade_dsh(app: AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // 与安装 / 导入 / 导出共用同一把锁：升级会改写 ai/node_modules，
        // 和正在打包或在跑的安装撞上会得到一份"文件互相打架"的目录
        let Some(_slot) = crate::core::runtime::try_acquire_install() else {
            return Err("已经在安装 / 导入 / 导出 AI 运行时了，请等这次跑完再升级 dsh".into());
        };
        let state = app.state::<AppState>();
        let job = state.process_mgr.job_arc();
        let Some(rt) = crate::core::runtime::resolve() else {
            return Err(format!(
                "{}::AI 运行时还没准备好，请先在「设置 > AI 运行时」里准备",
                ERR_RUNTIME_MISSING
            ));
        };
        // 自带运行时走设置里的源；手动那份沿用用户自己的 npm 配置
        let registry = if rt.source == crate::core::runtime::RuntimeSource::Private {
            Some(configured_npm_registry(&state.db).map_err(|e| {
                format!("npm 源设置不合法，请到「设置 > AI 运行时」修正：{}", e)
            })?)
        } else {
            None
        };
        // 先停会话再动 dsh 的文件（Windows 文件锁）
        stop_all_sessions(&app)?;
        crate::core::runtime::install_or_upgrade_dsh(&rt, job.as_deref(), registry.as_deref())
            .map_err(|f| format!("{}::{}", ERR_RUNTIME_BROKEN, f.to_message()))
    })
    .await
    .map_err(|e| format!("升级 dsh 任务失败: {}", e))?
}

// ─── 私有运行时（设置面板 + 错误卡的入口） ─────────────────────

/// 运行时状态（设置面板展示 + 错误卡判断该给哪个按钮）
#[derive(Clone, Serialize)]
pub struct AiRuntimeStatus {
    /// 目录与指针齐全
    pub ready: bool,
    /// 这一对路径来自哪里（`manual` = 用户手动指定）
    pub source: Option<crate::core::runtime::RuntimeSource>,
    /// 自带 Node 的版本（如 `v24.21.0`；手动指定时为空）
    pub node_version: Option<String>,
    /// 实测到的 dsh 版本（跑得起来时才有）
    pub dsh_version: Option<String>,
    /// 装了但跑不起来时的原因（人话 + 原话）
    pub problem: Option<String>,
    /// 占用磁盘字节数（"卸载能腾出多少"）
    pub size_bytes: u64,
    /// 当前生效的那对路径（出问题时能告诉用户它在哪）
    pub path: String,
    /// 自动装的那份的安装目录（与 `path` 不同：手动指定时 path 指向别处，而
    /// "卸载"删的始终是这一个）
    pub install_dir: String,
    /// 是否设了手动指定（界面据此显示「清除」入口）
    pub has_manual: bool,
    /// 安装步骤名（界面据此画步骤条，不必自己维护一份字符串）
    pub steps: Vec<String>,
}

fn runtime_status(job: Option<&crate::core::job_object::JobObject>) -> AiRuntimeStatus {
    let probe = crate::core::ai::probe_dsh(job);
    // 展示用的路径：手动指定时给用户看他指定的那对，否则给自动装的那份
    let path = crate::core::runtime::resolve()
        .map(|r| format!("{} + {}", r.node_exe, r.dsh_js))
        .unwrap_or_else(|| crate::core::runtime::runtime_root().display().to_string());
    AiRuntimeStatus {
        ready: probe.ready,
        source: probe.source,
        node_version: probe.node_version,
        dsh_version: probe.version,
        problem: probe.problem,
        size_bytes: crate::core::runtime::size_on_disk(),
        path,
        install_dir: crate::core::runtime::runtime_root().display().to_string(),
        has_manual: crate::core::runtime::has_manual(),
        steps: crate::core::runtime::STEPS.iter().map(|s| s.to_string()).collect(),
    }
}

/// 查询运行时状态（**不实跑**以外的开销很小；设置面板进入时调一次）
#[tauri::command]
pub async fn ai_runtime_status(app: AppHandle) -> Result<AiRuntimeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let job = app.state::<AppState>().process_mgr.job_arc();
        Ok(runtime_status(job.as_deref()))
    })
    .await
    .map_err(|e| format!("查询 AI 运行时状态失败: {}", e))?
}

/// 安装 / 重新安装 AI 运行时（下载 Node + 装 dsh，首次约 300MB）。
///
/// **先停 AI 会话**：正在跑的 dsh 就是私有 `node.exe`，不先停就删不掉/覆盖不了旧目录
/// （Windows 文件锁）。进度经 `ai-runtime-progress` 事件推送。
#[tauri::command]
pub async fn ai_runtime_install(
    app: AppHandle,
) -> Result<AiRuntimeStatus, crate::core::runtime::RuntimeFailure> {
    tauri::async_runtime::spawn_blocking(move || {
        let Some(_slot) = crate::core::runtime::try_acquire_install() else {
            return Err(crate::core::runtime::RuntimeFailure::busy());
        };
        let state = app.state::<AppState>();
        // 源设置写错要在下载 36MB Node 之前就失败，而不是等到装 dsh 那一步
        let registry = configured_npm_registry(&state.db).map_err(|e| {
            crate::core::runtime::RuntimeFailure::setting(
                "npm 源设置不合法，请先在「设置 > AI 运行时」修正",
                e,
            )
        })?;
        stop_all_sessions(&app)
            .map_err(|e| crate::core::runtime::RuntimeFailure::internal(format!("先停会话失败: {}", e)))?;
        let job = state.process_mgr.job_arc();

        let emitter = app.clone();
        let result = crate::core::runtime::install(job.as_deref(), Some(&registry), &|p| {
            // 进度推送失败不影响安装本身（前端没监听就没人收），但必须留痕
            if let Err(e) = emitter.emit("ai-runtime-progress", p) {
                log::warn!("[ai] 推运行时进度失败: {}", e);
            }
        });
        let rt = result?;
        log::info!("[ai] 私有运行时就绪: node={} dsh={}", rt.node_version, rt.dsh_js);
        Ok(runtime_status(job.as_deref()))
    })
    .await
    .unwrap_or_else(|e| Err(crate::core::runtime::RuntimeFailure::internal(e.to_string())))
}

/// 卸载 AI 运行时（删掉 `~/.nexus/runtime`，腾出约 300MB）。
///
/// **只删运行时自己的目录**——`~/.dsh` 一个字节都不碰（那里是登录凭据、会话历史、
/// 浏览器 profile，删了等于让用户重新登录并丢掉全部会话）。
#[tauri::command]
pub async fn ai_runtime_uninstall(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        // 卸载会删掉整个 runtime 目录：与安装 / 导入 / 导出互斥，否则会删到一半被读/写
        let Some(_slot) = crate::core::runtime::try_acquire_install() else {
            return Err("已经在安装 / 导入 / 导出 AI 运行时了，请等这次跑完再卸载".into());
        };
        // 正在跑的 dsh 就是私有 node.exe：不先停就是 EBUSY（删不掉）
        stop_all_sessions(&app)?;
        crate::core::runtime::uninstall()
    })
    .await
    .map_err(|e| format!("卸载 AI 运行时任务失败: {}", e))?
}

/// **手动指定**运行时（A 方案）：填 `node.exe` 与 dsh 的路径，绕开下载。
///
/// 给两类机器用：① 内网/下载不通，拿不到那 300MB；② 机器上本来就有可用的 Node + dsh。
/// 保存前会**当场实测一次**（`dsh --version` 要吐出真版本号）——设一个跑不起来的路径
/// 等于把 AI 设死，而"保存成功了却不能用"是最难查的那种失败。
#[tauri::command]
pub async fn ai_runtime_set_manual(
    app: AppHandle,
    node_exe: String,
    dsh_path: String,
) -> Result<AiRuntimeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let job = app.state::<AppState>().process_mgr.job_arc();
        // 换解释器要先停会话：旧会话的 node.exe 还占着，而且留着它会让"换没换成功"看不出来
        stop_all_sessions(&app)?;
        crate::core::runtime::set_manual(&node_exe, &dsh_path, job.as_deref())?;
        Ok(runtime_status(job.as_deref()))
    })
    .await
    .map_err(|e| format!("保存手动指定的运行时失败: {}", e))?
}

/// 清除手动指定，回到用 Nexus 自带的那份
#[tauri::command]
pub async fn ai_runtime_clear_manual(app: AppHandle) -> Result<AiRuntimeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let job = app.state::<AppState>().process_mgr.job_arc();
        stop_all_sessions(&app)?;
        crate::core::runtime::clear_manual()?;
        Ok(runtime_status(job.as_deref()))
    })
    .await
    .map_err(|e| format!("清除手动指定的运行时失败: {}", e))?
}

// ─── 离线搬运：导出 / 导入运行时压缩包 ─────────────────────────

/// 打包 / 导入进度事件名（与前端 `AI_RUNTIME_TRANSFER_PROGRESS_EVENT` 一致）
pub const AI_RUNTIME_TRANSFER_PROGRESS_EVENT: &str = "ai-runtime-transfer-progress";

/// 进度回调 → Tauri 事件。推送失败不影响传输本身（前端没监听就没人收），但必须留痕。
fn transfer_progress_emitter(
    app: &AppHandle,
) -> impl Fn(crate::core::runtime::RuntimeTransferProgress) + 'static {
    let app = app.clone();
    move |p| {
        if let Err(e) = app.emit(AI_RUNTIME_TRANSFER_PROGRESS_EVENT, p) {
            log::warn!("[ai] 推运行时传输进度失败: {}", e);
        }
    }
}

/// 目标目录是否属于"用户已授权"的范围：**原生对话框里刚确认的目录**，或已登记的项目/
/// 服务目录。
///
/// 为什么不用 `check_write_path_allowed`：它只认 `allowed_roots`（项目/服务目录），
/// 不含 `confirmed_dirs`——而导出运行时的典型落点恰恰是桌面、下载目录或别的盘，
/// 用那套会把正常流程拒掉。这里直接认对话框的确认结果（SEC-19 的授权点本来就是对话框），
/// 并额外套用与 `open_verified_file` 相同的禁区判定（系统目录 / 主目录 / 自身安装目录）。
fn dir_is_authorized(
    paths: &crate::commands::paths::PathAllowlist,
    roots: &[std::path::PathBuf],
    dir: &std::path::Path,
) -> bool {
    if paths.confirmed_dirs().iter().any(|d| d == dir) {
        return true;
    }
    roots.iter().any(|root| dir.starts_with(root))
}

/// 导出目标路径的校验 + 规范化（目标可以尚不存在，按父目录校验）。
fn resolve_export_target(
    paths: &crate::commands::paths::PathAllowlist,
    roots: &[std::path::PathBuf],
    target: &str,
) -> Result<std::path::PathBuf, String> {
    let p = std::path::Path::new(target);
    let parent = p.parent().ok_or_else(|| "访问被拒绝：导出位置没有父目录".to_string())?;
    let name = p.file_name().ok_or_else(|| "访问被拒绝：导出路径缺少文件名".to_string())?;
    let name = name.to_string_lossy();
    if name.is_empty() || name.contains(['/', '\\', ':']) || name == "." || name == ".." {
        return Err("访问被拒绝：导出文件名不合法".into());
    }

    let canon_parent = std::fs::canonicalize(parent)
        .map_err(|e| format!("解析导出目录 {} 失败: {}", parent.display(), e))?;
    if let Some(reason) = crate::commands::paths::dangerous_dir_reason(&canon_parent) {
        return Err(format!("导出位置不能是{}（{}）", reason, canon_parent.display()));
    }
    if !dir_is_authorized(paths, roots, &canon_parent) {
        return Err("访问被拒绝：请用「导出运行时」按钮里的保存对话框选择位置".into());
    }

    let resolved = canon_parent.join(&*name);
    // 目标已存在：按句柄复核最终目标，挡住"对话框确认后父目录被换成联接点"
    if resolved.exists() {
        let f = std::fs::File::open(&resolved)
            .map_err(|e| format!("无法写入 {}: {}", resolved.display(), e))?;
        let real = crate::commands::paths::final_path_of_handle(&f)?;
        if let Some(reason) = crate::commands::paths::dangerous_dir_reason(&real) {
            return Err(format!("导出位置不能是{}（{}）", reason, real.display()));
        }
        let real_parent = real.parent().ok_or_else(|| "访问被拒绝".to_string())?;
        if !dir_is_authorized(paths, roots, real_parent) {
            return Err("访问被拒绝：导出位置不在已确认的目录内".into());
        }
        return Ok(real);
    }
    Ok(resolved)
}

/// 导入来源的校验：打开句柄 + 按最终路径复核（SEC-4）。返回的句柄直接交给解压，
/// 避免"校验后路径被换掉"的窗口。
///
/// 与导出同一套授权口径：文件必须来自**刚在原生打开对话框里确认过的目录**，
/// 或已登记的项目/服务目录；系统目录 / 主目录 / 临时目录等禁区一律拒绝。
fn open_import_source(
    paths: &crate::commands::paths::PathAllowlist,
    roots: &[std::path::PathBuf],
    source: &str,
) -> Result<(std::fs::File, std::path::PathBuf), String> {
    let file = std::fs::File::open(source)
        .map_err(|e| format!("无法读取文件 {}: {}", source, e))?;
    let real = crate::commands::paths::final_path_of_handle(&file)?;
    let parent = real.parent().ok_or_else(|| "访问被拒绝：文件没有父目录".to_string())?;
    if let Some(reason) = crate::commands::paths::dangerous_dir_reason(parent) {
        return Err(format!("导入文件不能来自{}（{}）", reason, parent.display()));
    }
    if !dir_is_authorized(paths, roots, parent) {
        return Err("访问被拒绝：请用「从压缩包导入」按钮选择文件".into());
    }
    Ok((file, real))
}

/// 导出当前**自带**的 AI 运行时为压缩包（内网 / 下载不通时搬运用）。
///
/// 只导出自带那份：手动指定的是任意 Node + dsh 安装，依赖闭包不可靠（见
/// `core::runtime::export_package`）。`path` 来自后端保存对话框——按 SEC-19 的口径
/// 先过写入白名单，凭空指定 `C:/Windows/...` 会被拒。
#[tauri::command]
pub async fn ai_runtime_export(
    app: AppHandle,
    path: String,
) -> Result<crate::core::runtime::RuntimeExportResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let target = path.trim();
        if target.is_empty() {
            return Err("导出路径不能为空".into());
        }
        let Some(_slot) = crate::core::runtime::try_acquire_install() else {
            return Err("已经在安装 / 导入 / 导出 AI 运行时了，请等这次跑完再导出".into());
        };

        // 授权点是**保存对话框**本身（SEC-19）：目标可能还不存在，按父目录校验；
        // 目标已存在时再按句柄复核最终路径（见 `resolve_export_target`）。
        let roots = state.paths.allowed_roots(&state.db);
        let resolved = resolve_export_target(&state.paths, &roots, target)?;

        let job = state.process_mgr.job_arc();
        let emit = transfer_progress_emitter(&app);
        crate::core::runtime::export_package(&resolved, job.as_deref(), &emit)
    })
    .await
    .map_err(|e| format!("导出 AI 运行时任务失败: {}", e))?
}

/// 从压缩包导入 AI 运行时（替换 Nexus 自带的那份）。
///
/// **先停 AI 会话**：正在跑的 dsh 就是旧目录里的 `node.exe`，Windows 上被占用就换不掉。
/// 解压 / 实测都在 staging 上完成，失败不动现有运行时；成功后最后写指针。
/// 导入成功会**清掉手动指定**——否则手动那份优先，导入完看起来"没生效"（界面确认框已说明）。
#[tauri::command]
pub async fn ai_runtime_import(
    app: AppHandle,
    path: String,
) -> Result<AiRuntimeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let source = path.trim();
        if source.is_empty() {
            return Err("导入路径不能为空".into());
        }
        let Some(_slot) = crate::core::runtime::try_acquire_install() else {
            return Err("已经在安装 / 导入 / 导出 AI 运行时了，请等这次跑完再导入".into());
        };

        // 路径来自后端打开对话框；按句柄复核真实目标（SEC-4），并把同一个句柄交给解压，
        // 避免"校验后路径被换掉"的窗口。
        let roots = state.paths.allowed_roots(&state.db);
        let (file, real) = open_import_source(&state.paths, &roots, source)?;

        // 旧会话的 node.exe 还占着文件，不先停就换不掉
        stop_all_sessions(&app)?;
        let job = state.process_mgr.job_arc();
        let emit = transfer_progress_emitter(&app);
        let rt = crate::core::runtime::import_package(
            file,
            &crate::core::runtime::path_for_display(&real),
            job.as_deref(),
            &emit,
        )?;

        // 手动指定优先于自带运行时：不清掉的话，导入完看起来"没生效"
        if crate::core::runtime::has_manual() {
            crate::core::runtime::clear_manual().map_err(|e| {
                format!(
                    "导入已完成，但清除手动指定失败：{}。请到「手动指定」里点「清除手动指定」",
                    e
                )
            })?;
        }
        log::info!(
            "[ai] 已导入 AI 运行时：node={} dsh={}",
            rt.node_version,
            rt.dsh_js
        );
        Ok(runtime_status(job.as_deref()))
    })
    .await
    .map_err(|e| format!("导入 AI 运行时任务失败: {}", e))?
}

/// AI 面板主文档允许停留的地址：about:blank 与环回 http(s)。
///
/// 其余 http(s) 由 `open_external_link` 交给系统浏览器（导航与新窗口两处 handler
/// 共用本判据）。`url` crate 的 `host_str()` 对 IPv6 返回带方括号的 `[::1]`，
/// 不带方括号的写法一并接受（防御未来改库行为）。
///
/// 2026-12-16 审计 S-11：旧实现放行**任意环回端口**——面板可被导航到本机任意服务页面，
/// 做 UI 伪装或对无鉴权本机服务发起 GET 操作。现在要求与面板自己的 dsh 端口同源
/// （`expected_port` = 创建面板时 URL 的端口；about:blank 始终放行）。
fn panel_own_url(url: &tauri::Url, expected_port: Option<u16>) -> bool {
    if url.scheme() == "about" {
        return true;
    }
    let loopback = matches!(url.scheme(), "http" | "https")
        && matches!(
            url.host_str(),
            Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]")
        );
    loopback && expected_port.is_none_or(|p| url.port_or_known_default() == Some(p))
}

/// 当前 AI 面板（dsh 会话）允许的端口：由 `create_ai_panel_webview` 在创建时写入。
/// 0 = 尚未创建过面板（此时应按 any 环回放行或拒绝由调用方决定）。
static AI_PANEL_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// 给通用导航守卫（`lib.rs` NavigationGuard）用：AI 面板只允许自己的 dsh 端口。
pub(crate) fn panel_navigation_allowed(url: &tauri::Url) -> bool {
    let p = AI_PANEL_PORT.load(Ordering::Relaxed);
    panel_own_url(url, (p != 0).then_some(p))
}

/// 把外站链接交给系统默认浏览器。
///
/// 为什么由 Nexus 一侧决定：dsh 的两条打开路径在嵌入场景都不可用——侧边栏内置
/// 浏览器是 sandbox iframe（GitHub 等站点用 `X-Frame-Options: deny` 拒绝被嵌，
/// 点开只有空白），新标签页的 `window.open` 被 wry 默认静默拒绝（没有处理器时
/// `args.SetHandled(true)`，连日志都没有）。打开系统浏览器是嵌入 WebView 处理外链的通行做法。
///
/// `plugin-shell` 的 Rust `open` 已被标记弃用（建议迁 `tauri-plugin-opener`）。这里
/// 继续用现有插件：应用已经注册它、前端的链接打开也走同一套 scope；为一次调用引入
/// 第二个 opener 插件（新依赖 + 新权限面）不划算。等整体迁移时一起换。
#[allow(deprecated)]
fn open_external_link(app: &AppHandle, url: &tauri::Url) {
    if !matches!(url.scheme(), "http" | "https") {
        log::warn!("[ai] 已拒绝打开非 http(s) 链接: {}", url);
        return;
    }
    match app.shell().open(url.to_string(), None) {
        // 留成功日志：排查"点了没反应"时，这行是"到底有没有走到系统浏览器"的直接观测。
        Ok(()) => log::info!("[ai] 外部链接已交给系统浏览器: {}", url),
        Err(e) => log::warn!("[ai] 打开外部链接失败（{}）: {}", url, e),
    }
}

/// 创建 AI 面板的内嵌子 WebView（带文档创建时注入的焦点记忆/恢复脚本）。
///
/// 与 JS 侧 `new Webview(...)`（plugin:webview|create_webview，unstable）等价，
/// 额外用 initialization_script 安装页面内焦点恢复器（scripts/ai_focus_restore.js）。
/// 为什么必须 Rust 侧：@tauri-apps/api 的 Webview 类没有 eval/initializationScript
/// 入口，注入只能走 Rust。
///
/// 参数较多是 IPC 契约决定的：这些字段由前端 `invoke` 逐个传入，合并成结构体会同时改变
/// 前端调用形状（属界面契约变更）。逐项豁免并说明理由，而不是全局关闭该 lint。
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn create_ai_panel_webview(
    app: AppHandle,
    window_label: String,
    label: String,
    url: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    // 当前项目目录：据此给 dsh 预置"上次会话"记忆（见 core::ai::latest_session_id）。
    // None = 不预置（未选项目/项目还没有会话）。
    project_cwd: Option<String>,
    // true = 恢复上次会话；false（默认）= 每次打开都新建会话（见 build_panel_init_script）
    resume_session: bool,
) -> Result<(), String> {
    let window = app
        .get_window(&window_label)
        .ok_or_else(|| format!("窗口不存在: {}", window_label))?;
    // URL 白名单：本命令在内嵌浏览器里加载任意 URL——不校验等于把"能渲染任意网页的
    // 窗口"开放给调用方（钓鱼/本地服务探测）。用 tauri::Url 解析而非字符串前缀匹配：
    // 前缀匹配挡不住 `http://localhost.evil.com`、`@` 用户信息段等写法。
    //
    // 回显一律走 `url_hint`（SEC-27）：这个 URL 带 dsh 的一次性 token（`?token=…`），
    // 而错误串会被渲染到 AI 面板上——用户截图或贴 issue 时就顺手把它带出去了
    let parsed: tauri::Url = url.parse().map_err(|e| format!("URL 解析失败 ({}): {}", url_hint(&url), e))?;
    let host_ok = matches!(parsed.host_str(), Some("localhost") | Some("127.0.0.1") | Some("::1"));
    if !host_ok || !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("AI 面板 URL 不允许: {}", url_hint(&url)));
    }
    // 记录本次 dsh 会话的端口：面板导航只允许停留在同端口（见 panel_own_url 的审计说明）
    let panel_port = parsed.port_or_known_default().unwrap_or(0);
    AI_PANEL_PORT.store(panel_port, Ordering::Relaxed);
    let url = tauri::WebviewUrl::External(parsed);
    // 几何值来自前端 invoke 参数：非有限值（NaN/±inf）与负坐标会让 WebView 创建失败
    // 或落在屏幕外；尺寸下限 1px（0 尺寸同样创建失败）
    let x = if x.is_finite() { x.max(0.0) } else { 0.0 };
    let y = if y.is_finite() { y.max(0.0) } else { 0.0 };
    let width = if width.is_finite() { width.max(1.0) } else { 1.0 };
    let height = if height.is_finite() { height.max(1.0) } else { 1.0 };

    // 每次打开面板：把 dsh 的"当前会话"记忆预置成**本项目**最近一次真正聊过的会话。
    //
    // 稳定端口（core::ai::stable_port_for_project）保证同一项目每次同一个 origin，
    // 但 origin 里的旧值不可信：可能是清空后的 `{}`，也可能是串到别的 workspace 的
    // 会话 id（多个 host 共用 session/workspace 列表，restoreSelection 打开旧会话时
    // 不校验归属；没有可用旧值时 dsh 用全局 recentWorkspace 兜底，被后启动的项目抢走）。
    // 旧实现"只在键不存在时写"因此修不了"打开 allright-crm 面板却进 rebucca 会话/目录"。
    // 写 localStorage 必须赶在 dsh 页面脚本之前，所以放进 initialization_script，并且
    // 每次无条件覆盖为本项目最新的非空白会话。
    // 「新建会话」模式不需要扫描会话目录（也就不用为一次打开付扫盘成本）
    let latest_session = match project_cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(cwd) if resume_session => {
            let cwd = cwd.to_string();
            tauri::async_runtime::spawn_blocking(move || crate::core::ai::latest_session_id(&cwd))
                .await
                .ok()
                .flatten()
        }
        _ => None,
    };
    let init_script = crate::core::ai::build_panel_init_script(
        include_str!("../scripts/ai_focus_restore.js"),
        latest_session.as_deref(),
        resume_session,
    );

    // 两个 handler 各持一份 AppHandle：外壳打开链接需要它，而 builder 是移入链式调用
    let nav_app = app.clone();
    let link_app = app.clone();
    let builder = tauri::webview::WebviewBuilder::new(label, url)
        // HTML5 drag and drop（与 JS 创建时 dragDropEnabled: false 同义）
        .disable_drag_drop_handler()
        // 自动填充关闭（与主窗口 tauri.conf.json 的 generalAutofillEnabled 同口径）：
        // 这是独立创建的 WebView，不读窗口配置；不关的话 dsh 页面的输入框同样会弹
        // WebView2 的「保存的信息」下拉。本地工具没有地址/联系人表单，这些建议只有干扰。
        .general_autofill_enabled(false)
        // 导航守卫：面板只允许停留在环回 http(s) 上。
        // 只校验创建前的 URL 是不够的——加载后页面里的链接、重定向与 JS 导航可以把面板
        // 带到任意 URL：应用框架内的界面伪装，或指向本机其它环回端口（含 Nexus 自己的 GUI）。
        // 外站 http(s) 例外处理：交给系统浏览器、面板留在原地（dsh 的链接点击已被注入
        // 脚本先一步接管，这里兜住重定向/脚本导航这类不经过点击的路径）。
        .on_navigation(move |url| {
            if panel_own_url(url, Some(panel_port)) {
                return true;
            }
            if matches!(url.scheme(), "http" | "https") {
                open_external_link(&nav_app, url);
            } else {
                log::warn!("[ai] 面板导航已拦截（非 http(s)）: {}", url);
            }
            false
        })
        // 外站链接的新窗口请求（window.open / target=_blank）：交给系统浏览器，
        // 不创建新的 Tauri WebView——那会绕开本页的导航守卫与几何管理。
        // 未注册本处理器时 wry 会直接静默拒绝，这正是"点链接没反应"的另一半原因。
        .on_new_window(move |url, _features| {
            open_external_link(&link_app, &url);
            tauri::webview::NewWindowResponse::Deny
        })
        // 文档创建时注入焦点记忆/恢复脚本 + 首次"上次会话"预置（每次导航重新执行，幂等）
        .initialization_script(&init_script)
        // 外链接管：捕获阶段先于 dsh 自己的 React onClick，把外站链接交给
        // on_new_window（→ 系统浏览器）。见脚本内说明。
        .initialization_script(include_str!("../scripts/ai_open_external_links.js"))
        // 屏蔽 dsh 页面自带的右键菜单：主界面的全局禁止（src/main.tsx）作用于主文档，
        // 覆盖不到本子 WebView。用 for_all_frames：iframe 内的右键弹的是该帧自己的
        // 菜单，父文档的 contextmenu 监听收不到（Windows 上 wry 本就注入所有帧，
        // 这里只是把各平台语义对齐）
        .initialization_script_for_all_frames(include_str!("../scripts/ai_disable_context_menu.js"));
    window
        .add_child(
            builder,
            tauri::LogicalPosition::new(x, y),
            tauri::LogicalSize::new(width, height),
        )
        .map_err(|e| format!("创建 AI 面板 WebView 失败: {}", e))?;
    Ok(())
}

/// Alt+Tab 切回后把系统键盘焦点交给 AI 面板子 WebView。
///
/// 为什么不用 tauri/wry 的 set_focus：其 Windows 底层是
/// CoreWebView2Controller::MoveFocus(Programmatic)——语义是「页面内 Tab 焦点循环
/// 移动」而非「交键盘焦点给控件」，实测破坏输入。正确做法：定位 WebView2 控件
/// 窗口（窗口类 "Chrome_WidgetWin_0"，探测确认与面板槽位矩形一致、属于应用进程
/// 主线程，SetFocus 合法）后调用 Win32 SetFocus。控件获得焦点后页面触发
/// window focus 事件 → 注入脚本自动恢复输入框（双保险）。
///
/// 非 Windows 平台无对应实现：命令仍在注册表中（保持跨平台可编译），调用返回错误。
#[tauri::command]
pub async fn ai_panel_focus(app: AppHandle, window_label: String, label: String) -> Result<(), String> {
    // 命令本体不带 cfg：lib.rs 的 generate_handler! 无条件注册本命令，
    // 函数被 cfg 掉会让非 Windows 目标整体编译失败。平台分支放在函数体内。
    #[cfg(windows)]
    {
        let window = app
            .get_window(&window_label)
            .ok_or_else(|| format!("窗口不存在: {}", window_label))?;
        let webview = app.get_webview(&label).ok_or_else(|| format!("AI 面板 WebView 不存在: {}", label))?;
        let w2 = window.clone();
        let wv2 = webview.clone();
        // 审计：旧实现只把「调度成功」当 Ok，真正 SetFocus 失败只落一条 warn —— 调用方
        // 分不清"已恢复焦点"和"没恢复"。用一次性通道把主线程结果传回来。
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        // run_on_main_thread：EnumChildWindows/SetFocus 的窗口属于 UI 线程，
        // SetFocus 要求调用线程与目标窗口同线程（或附加输入队列）——必须在主线程执行
        window
            .run_on_main_thread(move || {
                let res = do_panel_focus(&w2, &wv2);
                match &res {
                    Ok(()) => log::info!("[ai] 系统焦点已交给 dsh 面板"),
                    Err(e) => log::warn!("[ai] 恢复 dsh 系统焦点失败: {}", e),
                }
                let _ = tx.try_send(res);
            })
            .map_err(|e| format!("主线程调度失败: {}", e))?;
        // 本命令是 async：阻塞等待放到 blocking 线程，别占 tokio worker
        tauri::async_runtime::spawn_blocking(move || {
            rx.recv_timeout(Duration::from_secs(3))
                .map_err(|_| "等待系统焦点恢复结果超时".to_string())?
        })
        .await
        .map_err(|e| format!("等待焦点恢复任务失败: {}", e))?
    }
    #[cfg(not(windows))]
    {
        // 其他平台没有 WebView2 控件窗口，也就没有 SetFocus 的等价做法
        let _ = (app, window_label, label);
        Err("系统焦点恢复仅 Windows 支持".into())
    }
}

#[cfg(windows)]
fn do_panel_focus(window: &tauri::Window, webview: &tauri::Webview) -> Result<(), String> {
    unsafe {
        // 1. 主窗口句柄 + 客户区屏幕原点（webview 的 position 相对客户区）
        let handle = match window.hwnd() {
            Ok(h) => h,
            Err(e) => return Err(format!("获取主窗口句柄失败: {}", e)),
        };
        let hwnd = handle.0 as isize;
        let mut pt = Point { x: 0, y: 0 };
        ClientToScreen(hwnd, &mut pt);

        let wpos = webview
            .position()
            .map_err(|e| format!("获取 WebView 位置失败: {}", e))?;
        let wsize = webview
            .size()
            .map_err(|e| format!("获取 WebView 尺寸失败: {}", e))?;
        let target = (
            pt.x + wpos.x,
            pt.y + wpos.y,
            pt.x + wpos.x + wsize.width as i32,
            pt.y + wpos.y + wsize.height as i32,
        );

        // 2. 枚举主窗口子窗口，按矩形精确匹配 WebView2 控件窗口（±2px 容差）
        let mut ctx = EnumCtx { target, found: 0 };
        EnumChildWindows(hwnd, Some(enum_proc), &mut ctx as *mut _ as isize);
        if ctx.found == 0 {
            return Err(format!("未找到 AI 面板 WebView 控件窗口 (target={:?})", target));
        }

        // 3. 键盘焦点交给控件（同线程队列，合法且是标准做法）
        let _prev = SetFocus(ctx.found);
        log::debug!("[ai] SetFocus hwnd={} (prev focus={:?})", ctx.found, _prev);
        Ok(())
    }
}

/// WebView2 控件窗口类名（Windows 内部实现细节，类名多年稳定）
#[cfg(windows)]
const WEBVIEW2_CONTROL_CLASS: &str = "Chrome_WidgetWin_0";

#[cfg(windows)]
#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(windows)]
#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[cfg(windows)]
struct EnumCtx {
    target: (i32, i32, i32, i32),
    found: isize,
}

#[cfg(windows)]
unsafe extern "system" fn enum_proc(hwnd: isize, l_param: isize) -> i32 {
    let ctx = &mut *(l_param as *mut EnumCtx);
    let mut buf = [0u16; 64];
    let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 {
        return 1;
    }
    let name = String::from_utf16_lossy(&buf[..n as usize]);
    if name != WEBVIEW2_CONTROL_CLASS {
        return 1;
    }
    let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    if GetWindowRect(hwnd, &mut r) == 0 {
        return 1;
    }
    let (tl, tt, tr, tb) = ctx.target;
    if (r.left - tl).abs() <= 2
        && (r.top - tt).abs() <= 2
        && (r.right - tr).abs() <= 2
        && (r.bottom - tb).abs() <= 2
    {
        ctx.found = hwnd;
    }
    1
}

/// 从原始 URL 串里取出**可安全回显**的部分：`scheme://host`，路径与查询串一律丢掉。
///
/// 存在理由（SEC-27）：AI 面板的 URL 带 dsh 的一次性 token（`?token=…`），而这个命令的
/// 错误串会被渲染到面板上（`PanelMessage detail=…`）——用户截图、贴 issue 时就把凭据带
/// 出去了。定位问题只需要 scheme 与 host，`user:pass@host` 这种写法也一并切掉。
/// 连 `://` 都没有的串不回显原文：它可能整串就是凭据。
fn url_hint(raw: &str) -> String {
    let Some((scheme, rest)) = raw.trim().split_once("://") else {
        return "(无法识别为 URL)".to_string();
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{}://{}", scheme, host)
}

#[cfg(windows)]
extern "system" {
    fn EnumChildWindows(
        hwnd_parent: isize,
        lp_enum_func: Option<unsafe extern "system" fn(isize, isize) -> i32>,
        l_param: isize,
    ) -> i32;
    fn GetClassNameW(hwnd: isize, lp_class_name: *mut u16, n_max_count: i32) -> i32;
    fn GetWindowRect(hwnd: isize, lp_rect: *mut Rect) -> i32;
    fn ClientToScreen(hwnd: isize, lp_point: *mut Point) -> i32;
    fn SetFocus(hwnd: isize) -> isize;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SEC-27：错误串里**不能**出现 token。
    ///
    /// 这条守的是"用户截图/贴 issue 时不顺带泄露凭据"——面板 URL 里 `?token=…` 是一次性的，
    /// 但一次性不等于泄露无害（它同时是 dsh 的会话凭据）。改动若把 `url_hint` 换回原串，
    /// 最后一条断言会红。
    /// 导出 / 导入的路径授权：**原生对话框确认过的目录必须被接受**（典型落点就是桌面、
    /// 下载目录或别的盘），未确认目录与禁区必须拒绝。
    ///
    /// 这条守的是本功能最容易"看起来能点、点完报访问被拒绝"的地方：`allowed_roots`
    /// 只含项目/服务目录，不含 `confirmed_dirs`，所以这里刻意不套模板导出那套校验。
    #[test]
    fn test_transfer_path_authorization() {
        let base = std::env::temp_dir().join(format!("nexus_ai_transfer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let confirmed = base.join("confirmed");
        let other = base.join("other");
        std::fs::create_dir_all(&confirmed).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let paths = crate::commands::paths::PathAllowlist::new();
        paths.remember_confirmed_dir(&confirmed);

        // ① 确认过的目录：新文件可以导出
        let target = confirmed.join("runtime.zip");
        let resolved = resolve_export_target(&paths, &[], &target.to_string_lossy()).unwrap();
        assert_eq!(
            resolved.parent().unwrap(),
            std::fs::canonicalize(&confirmed).unwrap()
        );
        assert!(resolved.ends_with("runtime.zip"));

        // ② 没确认、也没登记：拒绝
        let unauthorized = other.join("runtime.zip");
        let err = resolve_export_target(&paths, &[], &unauthorized.to_string_lossy()).unwrap_err();
        assert!(err.contains("访问被拒绝"), "{}", err);

        // ③ 已登记的根目录同样可用（项目内导出）
        let roots = [std::fs::canonicalize(&other).unwrap()];
        let resolved =
            resolve_export_target(&paths, &roots, &unauthorized.to_string_lossy()).unwrap();
        assert!(resolved.ends_with("runtime.zip"));

        // ④ 文件名带 ADS 冒号：拒绝
        let ads = confirmed.join("runtime.zip:evil");
        let err = resolve_export_target(&paths, &[], &ads.to_string_lossy()).unwrap_err();
        assert!(err.contains("文件名不合法"), "{}", err);

        // ⑤ 禁区（临时目录本身）：即使被"确认"也拒绝
        let tmp_target = std::env::temp_dir().join("runtime.zip");
        let err = resolve_export_target(&paths, &[], &tmp_target.to_string_lossy()).unwrap_err();
        assert!(err.contains("不能是"), "{}", err);

        // ⑥ 导入来源：句柄 + 父目录授权
        let zip = confirmed.join("in.zip");
        std::fs::write(&zip, b"PK").unwrap();
        let (_f, real) = open_import_source(&paths, &[], &zip.to_string_lossy()).unwrap();
        assert_eq!(real, std::fs::canonicalize(&zip).unwrap());

        // 不存在的文件：先报"读不到"（也要带路径）
        let missing = other.join("missing.zip");
        let err = open_import_source(&paths, &[], &missing.to_string_lossy()).unwrap_err();
        assert!(err.contains("无法读取文件"), "{}", err);

        // 存在但目录未授权：拒绝
        let other_zip = other.join("in.zip");
        std::fs::write(&other_zip, b"PK").unwrap();
        let err = open_import_source(&paths, &[], &other_zip.to_string_lossy()).unwrap_err();
        assert!(err.contains("访问被拒绝"), "{}", err);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// AI 面板只允许停留环回与 about:blank；外站 http(s) 走系统浏览器（见 handler）。
    #[test]
    fn test_panel_navigation_policy() {
        let url = |s: &str| s.parse::<tauri::Url>().expect("URL 解析");
        assert!(panel_own_url(&url("about:blank"), Some(39662)));
        assert!(panel_own_url(&url("http://localhost:39662/?token=x"), Some(39662)));
        assert!(panel_own_url(&url("http://127.0.0.1:3000/"), Some(3000)));
        assert!(
            panel_own_url(&url("http://[::1]:1420/"), Some(1420)),
            "IPv6 环回同样放行（host_str 带方括号）"
        );
        assert!(!panel_own_url(&url("https://github.com/"), Some(39662)));
        assert!(!panel_own_url(&url("http://localhost.evil.com/"), Some(39662)));
        assert!(!panel_own_url(&url("file:///C:/Windows/"), Some(39662)));
        assert!(!panel_own_url(&url("https://127.0.0.1.evil.com/"), Some(39662)));
        // 审计 S-11：环回**其它端口**不再是"自己"（面板可被导航到本机其它服务做 UI 伪装）
        assert!(!panel_own_url(&url("http://localhost:39663/"), Some(39662)));
        assert!(!panel_own_url(&url("http://127.0.0.1:1420/"), Some(39662)));
        assert!(!panel_own_url(&url("http://[::1]:1420/"), Some(39662)));
        // 未传期望端口（通用兜底）：维持旧的环回放行
        assert!(panel_own_url(&url("http://127.0.0.1:3000/"), None));
    }

    #[test]
    fn test_url_hint_drops_token_and_credentials() {
        let real = "http://127.0.0.1:49152/?token=abc123secret";
        assert_eq!(url_hint(real), "http://127.0.0.1:49152");
        assert!(!url_hint(real).contains("abc123secret"));
        // 用户信息段（user:pass@host）同样不进提示
        assert_eq!(url_hint("https://user:pw@example.com/x?y=1"), "https://example.com");
        // 路径/片段/查询只按第一个分隔符切
        assert_eq!(url_hint("http://localhost:8080#frag"), "http://localhost:8080");
        // 解析不出 scheme：不回显原文（它可能整串就是凭据）
        assert_eq!(url_hint("token=abc123secret"), "(无法识别为 URL)");
    }
}
