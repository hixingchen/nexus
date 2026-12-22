mod commands;
mod core;
mod database;
mod error;
pub mod logger;
mod mcp;
mod mcp_commands;
mod models;
mod tray;

/// 登录前启动器入口（独立 `nexus-boot-runner.exe --manifest <path>`；
/// `Nexus.exe --boot-runner` 分支保留用于旧任务/开发调试）。
///
/// 单独成模块而不是塞进 `run()`：runner 不能初始化 Tauri/WebView，也不能注册单实例
/// 插件——否则它会被 GUI 的启动流程当成第二个 Nexus 拦下。
pub mod boot_runner;

/// IPC 字段命名契约测试（响应 snake_case / 请求 camelCase），仅测试构建参与编译
#[cfg(test)]
mod contract;

/// 内部命令收口的守卫测试（源码扫描，GUARD-1），仅测试构建参与编译
#[cfg(test)]
mod spawn_guard;

use std::sync::Arc;
use tauri::Manager;

use crate::core::ai::AiSession;
use crate::core::file_watcher::FileWatcher;
use crate::core::process::ProcessManager;
use crate::core::tree_watcher::TreeWatcher;
use crate::database::Database;

pub struct AppState {
    pub db: Database,
    pub process_mgr: ProcessManager,
    pub file_watcher: FileWatcher,
    /// 文件树实时刷新：只监听当前展开的目录（见 core::tree_watcher）。
    pub tree_watcher: TreeWatcher,
    /// 文件访问白名单：状态（项目根 / 已确认目录 / 解析缓存）与规则同住一处。
    ///
    /// 为什么收成一个字段：这三项此前是三个独立字段，而所有注册命令都能拿到 `AppState`——
    /// "哪些代码能改白名单"在类型上给不出答案，只能 grep 字段名。见 `core::paths`。
    pub paths: crate::core::paths::PathAllowlist,
    /// 工具命令运行表（run_id → pid/启动时间）。
    ///
    /// 为什么由 `AppState` 持有而不是进程全局 static（ARCH-25）：静态表让命令体只能从
    /// "全进程唯一的那张表"取数——同一测试二进制里的用例互相干扰，而"stop 按 run_id 终止
    /// 进程树"这条路径每一段都有失败史却没有一段测试。见 `core::tool_cmd_table::ToolCmdTable`。
    pub tool_cmds: crate::core::tool_cmd_table::ToolCmdTable,
    /// 项目批量启动的取消控制：「全部停止」可中断仍在排队启动的服务。
    pub project_start: crate::core::start_control::ProjectStartControl,
    /// 搜索代数：每次发起内容搜索递增，正在跑的旧搜索据此尽早退出
    /// （Arc 是为了能把它克隆进 spawn_blocking 的闭包）
    pub search_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 多项目 AI 会话池：key = `core::ai::cwd_key(cwd)`（每个项目目录各一个 dsh 进程 + MCP 服务）。
    /// 同一时刻可运行多个项目的会话；切项目不停止别的会话。
    pub ai: std::sync::Mutex<std::collections::HashMap<String, AiSession>>,
    /// 每个 cwd 的启动代数：同一 cwd 的 start/stop 用它取消在途启动（不同 cwd 互不影响）
    pub ai_epochs: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// 每个 cwd 的 MCP 工具服务不可用原因（不存在 = 可用或尚未启动）。
    ///
    /// 工具服务起不来**不能阻塞 dsh 启动**（仍可正常聊天），但也不能静默：
    /// 前端按这个原因显示「AI 操作能力不可用」。
    pub mcp_error: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// 每个 cwd 的「本轮注入」状态：会话绑定项目 + 自检结果槽位（与 `/ai/knowledge`
    /// 共享同一个 Arc）。只供查看入口读取；会话开始/停止时由 `mcp::start_session` /
    /// `commands::ai` 维护。
    pub ai_injection: std::sync::Mutex<std::collections::HashMap<String, crate::mcp::AiInjectionSlot>>,
    /// 通过快捷方式/文件夹拖入打开、等待前端消费的目录。
    ///
    /// 路径只由后端采集（OS 拖放事件 / argv），前端只能消费，不能传任意路径。
    pub pending_open_paths: std::sync::Mutex<Vec<String>>,
}

/// 统一的资源清理逻辑
///
/// 幂等设计：多次调用安全（stop_all 对空集合是 no-op）。
/// 清理顺序：服务进程 → AI 会话 → 文件监听
///
/// 调用点：`commands::app::prepare_exit`（独立线程，用户确认关闭后）与
/// `RunEvent::Exit`（兜底）。**不要**再放回 `WindowEvent::CloseRequested`——
/// 那里现在只是"请求关闭"，用户可能取消（未保存草稿确认），且同步清理会冻结窗口。
pub(crate) fn cleanup_resources(state: &AppState) {
    let start = std::time::Instant::now();

    // 1. 停止所有服务进程（最高优先级，含 taskkill /T /F + wait）
    state.process_mgr.stop_all();
    log::info!("[nexus] 清理: 服务进程已停止 ({:.0}ms)", start.elapsed().as_millis());

    // 2. 停止全部 AI 会话（每个项目一个 dsh web；Job Object 兜底应用崩溃场景）
    if let Ok(mut h) = state.ai.lock() {
        for (_, mut s) in h.drain() {
            log::info!("[nexus] 清理: 停止 dsh web (pid={})", s.pid);
            s.stop();
        }
    }

    // 3. 停止文件监听
    state.file_watcher.stop_all();
    // 3.1 停止文件树的目录监听（只含当前展开目录，非递归）
    state.tree_watcher.stop_all();

    log::info!("[nexus] 清理完成 (总耗时 {:.0}ms)", start.elapsed().as_millis());
}

/// WebView2 用户数据目录里的 cookie 存储位置（Windows）。
///
/// 目录名来自 `tauri.conf.json` 的 `identifier`：Tauri/wry 在 Windows 上按
/// `%LOCALAPPDATA%\<identifier>\EBWebView` 存放 WebView2 数据（运行中的进程命令行
/// 可直接验证）。**不要在这里硬编码目录名**——标识曾从 `com.nexus.app` 改为
/// `com.hixingchen.nexus`，而清理函数仍写死旧名，于是清理变成空转：日志里
/// "已清理"在 2026-10-29 之后彻底消失，cookie 继续在新的 profile 里累积。
/// 用 `include_str!` 读构建期的同一份配置，改名时这里自动跟随。
#[cfg(windows)]
fn webview_cookie_dir() -> Option<std::path::PathBuf> {
    #[derive(serde::Deserialize)]
    struct TauriConf {
        identifier: String,
    }
    let raw = include_str!("../tauri.conf.json").trim_start_matches('\u{feff}');
    let conf: TauriConf = serde_json::from_str(raw).ok()?;
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(
        std::path::PathBuf::from(local)
            .join(conf.identifier)
            .join("EBWebView")
            .join("Default")
            .join("Network"),
    )
}

/// WebView2 cookie 存储清理（Windows，必须在 WebView 创建前调用）。
///
/// 背景：dsh 每次会话签发新 cookie（名带随机串 `dsh-auth-<rand>`，Max-Age 30 天），
/// localhost 域 cookie 只增不减 → 请求头膨胀 → dsh 服务器对插件 bundle 请求返回
/// 431 (Request Header Fields Too Large) → 「failed to load plugins」永久错误。
/// Nexus 自身不依赖任何 cookie（本地应用），每次启动清空无副作用。
///
/// 失败必须可见（warn）：这条清理此前静默失效了一个多月，而它正是 431 的唯一防线
/// ——"配置写了 ≠ 生效了"（铁律 21）。
#[cfg(windows)]
fn purge_webview_cookies() {
    let Some(dir) = webview_cookie_dir() else {
        log::warn!("[nexus] 无法确定 WebView2 数据目录（identifier/LOCALAPPDATA 缺失），已跳过 cookie 清理");
        return;
    };
    for name in ["Cookies", "Cookies-journal", "Cookies-wal", "Cookies-shm"] {
        let f = dir.join(name);
        if !f.exists() {
            continue;
        }
        match std::fs::remove_file(&f) {
            Ok(_) => log::info!("[nexus] 已清理 WebView2 cookie 存储: {}", name),
            Err(e) => log::warn!(
                "[nexus] 清理 cookie 失败（{}，webview 可能运行中）: {}",
                f.display(),
                e
            ),
        }
    }
}

/// 安装 panic 钩子：panic 写进 `<数据目录>/logs/panic.log`，再交给原钩子。
///
/// 为什么必须有：release 是 `windows_subsystem = "windows"`，默认钩子只写 stderr
/// （没有控制台 → 信息直接丢失）。更关键的是 tao 会把主线程回调里的 panic 捕获、
/// 在消息循环里 `resume_unwind`（tao 0.35.3 `windows/event_loop.rs`），于是 panic
/// 会一路退出 `app.run()`/`main`：现象是"程序无声消失"，且 **WER 不会记录**
/// （Rust unwind 不是 SEH 异常）。没有这条落盘，"主线程 panic"与"被外部结束"
/// 在日志上完全无法区分。
///
/// 不能用 `log::` 宏：panic 可能发生在持有日志锁的那条调用里（重入同一把
/// `std::sync::Mutex` 会死锁），所以这里用独立文件句柄直接追加。
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f");
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let backtrace = std::backtrace::Backtrace::force_capture();

        let dir = data_dir().join("logs");
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("panic.log"))
        {
            use std::io::Write;
            let _ = writeln!(
                f,
                "{ts} PANIC pid={} thread={thread_name}\n  at {location}\n  {payload}\nbacktrace:\n{backtrace}\n",
                std::process::id()
            );
            let _ = f.flush();
        }
        // 保留原行为：dev 控制台仍能看到 panic
        prev(info);
    }));
}

/// Nexus 自己的数据目录（数据库 + 日志）。
///
/// `NEXUS_DATA_DIR` 可覆盖它，用途是**跑一个与真实数据完全隔离的实例**——
/// 端到端验证（"真机跑一次"）不能拿用户的真实库做实验，而 `dirs::home_dir()` 在
/// Windows 上走 Known Folder API、**不认 `USERPROFILE`**，没有这个开关就没法隔离。
/// 未设置时行为与之前完全一致（`~/.nexus`）。
///
/// 注意：**只影响 Nexus 自己的数据**。白名单里的"用户目录"（`commands/editor.rs`）
/// 与 CFR 找 jar 的位置（`core/decompiler.rs`）必须仍指向真实用户目录——那两处跟着
/// 数据目录走会让被隔离的实例看不到真实的用户主目录。
pub(crate) fn data_dir() -> std::path::PathBuf {
    match std::env::var_os("NEXUS_DATA_DIR") {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".nexus"),
    }
}

/// 允许 webview 停留的 URL（导航守卫的**唯一判据**，单独成函数以便单测）。
///
/// 允许三类：
/// - **应用自身来源**：`tauri://localhost`（macOS/Linux）与 `http(s)://tauri.localhost`
///   ——**后者才是 Windows 打包版实际用的**（wry 的 workaround 形式，见 tauri 的
///   `WebviewUrl` 解析）。只放行前者会让打包版被自己的守卫拦下（白屏），而单测照样绿
///   ——第一版就是这么写的，发布前的复核才发现。
/// - `about:blank`：部分引擎初始化时会先导航到它，拦掉会让面板白屏
/// - 环回上的 http(s)：dev 的 Vite 服务与 AI 面板的 dsh 会话都在环回上
///
/// 为什么要有这道闸（SEC-25）：`tauri.conf.json` 的 CSP 只挂在 `tauri://` 协议的资源响应上，
/// **dev 态的文档来自 Vite、不经该协议，CSP 完全不生效**；而主窗口此前没有任何导航守卫
/// （AI 子 WebView 有，见 `commands/ai.rs`）。导航走的是 webview 自己，不受 CSP 的
/// `frame-src`/`form-action` 约束——一次 `location = 'http://…'` 就能把整个界面换成
/// 任意网页（应用框架内的界面伪装）。
fn navigation_allowed(url: &tauri::Url) -> bool {
    if url.scheme() == "about" || url.scheme() == "tauri" {
        return true;
    }
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    matches!(
        url.host_str(),
        // 打包态自身来源（Windows）；`*.localhost` 里只有这一个是我们自己
        Some("tauri.localhost")
        // 环回：dev 的 Vite 与 AI 面板的 dsh；`localhost.evil.com` 这类 host 不等，照拦。
        // IPv6 在 `url` 的 host_str() 里带方括号（`[::1]`），两种写法都接受。
        | Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]")
    )
}

/// 主窗口（label = "main"）的导航白名单：自身来源 + dev server（恰好 1420 端口）。
///
/// 审计 S-11：`navigation_allowed` 的「环回任意端口」对主窗口过宽——主窗口被导航到
/// 本机其它服务页面即可做界面伪装。AI 子 WebView 由 `commands::ai::panel_navigation_allowed`
/// 按 dsh 自己的端口收紧（创建面板时记录）。
fn main_navigation_allowed(url: &tauri::Url) -> bool {
    if url.scheme() == "about" || url.scheme() == "tauri" {
        return true;
    }
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    match url.host_str() {
        // 打包态自身来源（Windows）
        Some("tauri.localhost") => true,
        // dev 的 Vite 固定 1420；环回其它端口一律不放行
        Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]") => url.port() == Some(1420),
        _ => false,
    }
}

/// 导航守卫插件：对**所有** webview 生效（主窗口 + AI 子 WebView）。
///
/// 为什么用插件而不是给主窗口加 builder 参数：`on_navigation` 在 tauri 2.11 只有 builder
/// 入口，而主窗口是 `tauri.conf.json` 声明式创建的——为了加一个回调把它改写成
/// `WebviewWindowBuilder`（decorations/dragDrop/尺寸全要复刻）风险远大于收益。
/// 插件 trait 的 `on_navigation` 由运行时在每个 webview 导航时调用，返回 false 即拦截。
struct NavigationGuard;

impl<R: tauri::Runtime> tauri::plugin::Plugin<R> for NavigationGuard {
    fn name(&self) -> &'static str {
        "nexus-navigation-guard"
    }

    fn on_navigation(&mut self, webview: &tauri::Webview<R>, url: &tauri::Url) -> bool {
        let label = webview.label();
        let ok = if label == "main" {
            main_navigation_allowed(url)
        } else if label.starts_with("ai-panel-") {
            crate::commands::ai::panel_navigation_allowed(url)
        } else {
            navigation_allowed(url)
        };
        if !ok {
            log::warn!(
                "[nexus] 已拦截 webview 导航（{} → {}）：只允许留在自身协议与环回地址上",
                label, url
            );
        }
        ok
    }
}


/// 启动致命错误落盘（`<数据目录>/logs/startup-error.log`）后退出。
///
/// 打包版没有控制台，启动期 panic 的表现是"双击后闪退、没有任何线索"；
/// 落盘 + 明确退出码让用户/支持者至少能拿到原因。
fn fatal_startup_error(msg: String) -> ! {
    log::error!("[nexus] 启动失败: {}", msg);
    let dir = data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("startup-error.log"), format!("{}\n", msg));
    eprintln!("[nexus] 启动失败: {}", msg);
    std::process::exit(1);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // WebView 创建前清空 cookie 库（见 purge_webview_cookies 注释）
    #[cfg(windows)]
    purge_webview_cookies();

    // 上次进程遗留的 MCP patch 文件（含一次性 Bearer token）：正常路径由
    // McpHandle::drop 删除，被强杀/崩溃/开发热重启时走不到。按文件名里的 pid 判活，
    // 只删已不存在进程的文件——本机可能同时跑着安装版与 dev 版（实测过）。
    #[cfg(windows)]
    crate::mcp::cleanup_stale_patch_files();

    let db = match Database::try_new() {
        Ok(db) => db,
        Err(e) => fatal_startup_error(format!("数据库初始化失败: {}", e)),
    };

    // 每次启动刷新开机启动 manifest：环境快照（PATH/NVM_HOME 等）可能因为用户在
    // Nexus 关闭期间装了 Node/nvm 而变化，而 runner 在登录前读的就是这份快照。
    // 失败只留痕：服务配置本身不受影响，下次保存/安装会重试。
    if let Err(e) = crate::core::boot::sync_all_manifests(&db) {
        log::warn!("[nexus] 启动时同步开机启动 manifest 失败: {}", e);
    }

    // 创建共享的 Job Object（通过 Arc 在 ProcessManager 间共享）
    // 失败时降级运行：子进程不会在父进程退出时自动终止，但应用仍可正常使用
    #[cfg(windows)]
    let job = match crate::core::job_object::JobObject::new() {
        Ok(j) => Some(Arc::new(j)),
        Err(e) => {
            log::error!("[nexus] ⚠ Job Object 创建失败，子进程自动清理已禁用，关闭应用后可能残留后台进程: {}", e);
            None
        }
    };

    // 初始化服务进程管理器并设置 Job Object
    let mut process_mgr = ProcessManager::new();
    #[cfg(windows)]
    {
        if let Some(ref job) = job {
            process_mgr.set_job(job.clone());
            // 反编译 JVM 等"不经过 ProcessManager"的子进程也要纳入同一 Job（见 core::job_object::shared）
            crate::core::job_object::set_shared(job.clone());
        }
    }

    let builder = tauri::Builder::default();
    // 单实例（仅打包版/release 注册）：重复启动（双击 .exe / 再次运行）不开第二个窗口——
    // 第二进程在插件 setup 阶段被拦截退出，第一实例收到回调把窗口唤起到前台。
    // 回调在第一实例主线程执行，window 操作安全；无需往第二进程传参（无协议关联）。
    // debug（tauri dev）不注册：开发阶段不做单实例限制，也不会与已运行的打包版互相拦截。
    #[cfg(not(debug_assertions))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
        // 第二实例可能是「把文件夹拖到快捷方式」拉起的：把其中的目录交给第一实例
        // 消费（创建或定位项目）。没有目录时保持原来的纯唤醒行为。
        crate::commands::app::queue_open_paths_from_args(app, &args);
        // 第二进程已被拦截退出，这里唯一的任务就是把第一实例唤到前台——**它失败就等于
        // 用户双击图标什么都没发生**，而此前三处 `let _ =` 与 None 分支一行日志都没有
        // （CQ-37），现场只剩"打不开"。与仓库其余位置的惯例一致（Job Object 降级、
        // logger 禁用都会留痕），这里把每一处失败都说出来。
        // 用 tray::main_window（get_window）而不是 get_webview_window：AI 面板子 WebView
        // 会让后者对主窗口永远返回 None（详见 tray::main_window 注释）。
        match crate::tray::main_window(app) {
            Some(window) => {
                if let Err(e) = window.unminimize() { log::warn!("[nexus] 单实例唤醒：取消最小化失败: {}", e); }
                if let Err(e) = window.show() { log::warn!("[nexus] 单实例唤醒：显示窗口失败: {}", e); }
                if let Err(e) = window.set_focus() { log::warn!("[nexus] 单实例唤醒：聚焦窗口失败: {}", e); }
            }
            None => log::warn!("[nexus] 单实例唤醒：找不到主窗口（窗口可能已销毁），本次唤醒无效"),
        }
    }));

    let app = builder
        // 导航守卫（SEC-25）：dev 态没有 CSP（文档来自 Vite，不经 tauri:// 协议），
        // 这道闸是那条路径上唯一的防护；打包态同样生效
        .plugin(NavigationGuard)
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        // 托盘初始化失败不阻塞应用启动：托盘不存在时用户仍能正常用主窗口，
        // 通知小窗仍由后端按需创建；只在日志里留可查的原因。
        .setup(|app| {
            if let Err(e) = crate::tray::init(app.handle()) {
                log::warn!("[nexus] 系统托盘初始化失败（将没有托盘图标）: {}", e);
            }
            Ok(())
        })
        // 剪贴板不走 tauri-plugin-clipboard-manager：文件列表粘贴只能由 Rust 侧
        // clipboard-win 写 CF_HDROP（见 commands/fileops.rs），插件只提供文本/图片 API，
        // 注册它等于多开一条用不到的 IPC 命令面（含 allow-write-text 等权限位）
        .manage(AppState {
            db,
            process_mgr,
            file_watcher: FileWatcher::new(),
            tree_watcher: TreeWatcher::new(),
            paths: crate::core::paths::PathAllowlist::new(),
            tool_cmds: crate::core::tool_cmd_table::ToolCmdTable::new(),
            project_start: crate::core::start_control::ProjectStartControl::default(),
            ai: std::sync::Mutex::new(std::collections::HashMap::new()),
            ai_epochs: std::sync::Mutex::new(std::collections::HashMap::new()),
            mcp_error: std::sync::Mutex::new(std::collections::HashMap::new()),
            ai_injection: std::sync::Mutex::new(std::collections::HashMap::new()),
            search_epoch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            // 冷启动（快捷方式/桌面拖入）：文件夹作为 argv 传入，前端 ready 后消费
            pending_open_paths: std::sync::Mutex::new(crate::commands::app::dirs_from_args(
                std::env::args().skip(1),
            )),
        })
        .invoke_handler(tauri::generate_handler![
            commands::editor::read_file,
            commands::editor::write_file,
            commands::search::search_files,
            commands::editor::list_directory,
            commands::editor::open_in_explorer,
            commands::editor::open_path_with_default_app,
            commands::editor::read_class_file,
            commands::editor::decompile_class,
            commands::editor::list_jar,
            commands::editor::read_jar_entry,
            commands::editor::read_image_data,
            commands::editor::read_file_base64,
            commands::editor::read_hex_page,
            commands::editor::open_terminal,
            commands::fileops::copy_files_to_clipboard,
            commands::fileops::paste_files,
            commands::fileops::create_file,
            commands::fileops::create_dir,
            commands::fileops::rename_path,
            commands::fileops::delete_path,
            commands::service::get_services,
            commands::service::add_service,
            commands::service::update_service,
            commands::service::delete_service,
            commands::service::reorder_services,
            commands::service::get_service_templates,
            commands::service::save_service_as_template,
            commands::service::add_service_from_template,
            commands::service::update_service_template,
            commands::service::create_service_template,
            commands::service::delete_service_template,
            commands::service::reorder_service_templates,
            commands::template_io::export_service_templates,
            commands::template_io::import_service_templates,
            commands::project::get_projects,
            commands::project::get_project_detail,
            commands::project::add_project,
            commands::project::update_project,
            commands::project::delete_project,
            commands::project::duplicate_project,
            commands::project::toggle_pin_project,
            commands::process::start_service,
            commands::process::check_service_start_conflict,
            commands::process::kill_port_occupant,
            commands::process::open_port_occupant,
            commands::process::stop_service,
            commands::process::restart_service,
            commands::process::build_and_restart_service,
            commands::process::build_and_start_service,
            commands::process::unfollow_service_log,
            commands::process::start_project_services,
            commands::process::stop_project_services,
            commands::process::get_running,
            commands::process::get_service_logs,
            commands::process::run_tool_command,
            commands::process::stop_tool_command,
            // 服务启停编排的单一入口（审计 ARCH-7②：预检/启动/挂监听不再在 前端/MCP 各写一遍）
            commands::service_workflow::start_service_workflow,
            commands::service_workflow::start_project_workflow,
            commands::service_workflow::stop_service_workflow,
            commands::service_workflow::build_restart_service_workflow,
            commands::service_workflow::build_start_service_workflow,
            commands::service_workflow::restart_service_workflow,
            commands::watcher::start_watching,
            commands::watcher::stop_watching,
            commands::tree_watcher::set_tree_watch_dirs,
            commands::tools::list_open_tools,
            commands::tools::detect_and_add_open_tools,
            commands::tools::save_open_tool,
            commands::tools::delete_open_tool,
            commands::tools::get_open_tool_usage,
            commands::tools::set_service_open_tool,
            commands::tools::list_service_open_tool_bindings,
            commands::tools::open_service_with_tool,
            commands::layout::save_layout,
            commands::layout::load_layout,
            // 恢复默认布局：清掉除「当前选中的项目」以外的布局键（见 commands/layout.rs）
            commands::layout::reset_layout,
            commands::editor::set_project_root,
            commands::ai::ai_status,
            commands::ai::ai_sessions,
            commands::ai::ai_start,
            commands::ai::ai_stop,
            commands::ai::get_ai_injection_preview,
            commands::ai::ai_check_update,
            commands::ai::ai_upgrade_dsh,
            commands::ai::ai_runtime_status,
            commands::ai::ai_runtime_install,
            commands::ai::ai_runtime_uninstall,
            commands::ai::ai_runtime_set_manual,
            commands::ai::ai_runtime_clear_manual,
            // 离线搬运：导出 / 导入运行时压缩包（内网 / 下载不通时用）
            commands::ai::ai_runtime_export,
            commands::ai::ai_runtime_import,
            commands::ai::create_ai_panel_webview,
            commands::ai::ai_panel_focus,
            // AI 规则（数据库管理 + 同步 dsh 全局指令文件，见 commands/ai_rules.rs）
            commands::ai_rules::get_ai_rules,
            commands::ai_rules::save_ai_rules,
            commands::ai_rules::set_ai_rules_auto_optimize,
            commands::ai_rules::reset_ai_rules,
            commands::ai_rules::list_ai_rules_history,
            commands::ai_rules::get_ai_rules_history_item,
            commands::ai_rules::restore_ai_rules,
            commands::knowledge::list_project_knowledge,
            commands::knowledge::upsert_project_knowledge,
            commands::knowledge::verify_project_knowledge,
            commands::knowledge::preview_project_knowledge_digest,
            commands::knowledge::delete_project_knowledge,
            commands::knowledge::export_project_knowledge,
            commands::knowledge::import_project_knowledge,
            // AI（MCP）高危操作的界面确认：返回用户是否允许（见 commands/mcp_confirm.rs）
            commands::mcp_confirm::mcp_confirm_response,
            commands::notify::notify_system,
            commands::notify::notice_ready,
            commands::notify::notice_clicked,
            tray::set_tray_project,
            commands::app::prepare_exit,
            commands::app::take_pending_projects,
            // 开机自启（设置 > 通用）：只写当前用户 Run 键，默认关闭；路径由后端取
            commands::autostart::get_autostart_enabled,
            commands::autostart::set_autostart_enabled,
            // 服务开机启动：S4U 计划任务 + 独立 runner（登录前启动）
            commands::boot::get_boot_runner_status,
            commands::boot::get_boot_services_status,
            commands::boot::install_boot_runner,
            commands::boot::uninstall_boot_runner,
            commands::boot::start_boot_runner,
            commands::boot::stop_boot_runner,
            commands::boot::set_service_boot_enabled,
            // 前端日志回传（NEW-28）：打包版没有控制台/devtools，前端错误只能这样落进
            // 与 Rust 侧同一条日志流水（截断 / 换行过滤 / 限流都在 logger 里做）
            commands::app::log_frontend,
            commands::app::pick_directory,
            commands::app::pick_save_file,
            commands::app::pick_open_file,
            commands::app::get_app_version,
            // Nexus 自己的数据/日志目录（设置 > 通用 > 数据与日志）：
            // 读取用 get_app_paths，打开用 open_app_dir（用途键，不收路径）
            commands::app::get_app_paths,
            commands::app::open_app_dir,
            // Node 运行时（独立工具，不参与服务配置）
            commands::node::get_node_runtime,
            commands::node::download_nvm_installer,
            commands::node::run_nvm_installer,
            commands::node::list_node_versions,
            commands::node::set_nvm_mirrors,
            commands::node::install_node_version,
            commands::node::uninstall_node_version,
            commands::node::use_node_version,
        ])
        .on_window_event(move |window, event| {
            // 主窗口一获得焦点就收起通知小窗：用户已经回到应用，置顶卡片没有理由
            // 继续挡在界面上（否则它覆盖的区域会截获点击，看起来像"按钮点不动"）。
            if let tauri::WindowEvent::Focused(true) = event {
                if window.label() == "main" {
                    crate::commands::notify::close_notice(window.app_handle());
                }
                return;
            }
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                // 通知小窗是后端自己创建的临时窗口：没有前端关窗守卫，关闭即关闭，
                // 不能套用主窗口的"交前端确认"日志（会让排障时误以为有东西在拦它）。
                if window.label() != "main" {
                    return;
                }
                // 这里**不做**清理：前端注册了 tauri://close-requested 监听后，Tauri 会自动
                // prevent_close 并把决定权交给前端（未保存草稿确认，见 src/components/layout/CloseGuard.tsx）。
                // 用户取消时窗口继续存在——此时停掉所有服务是错的。
                // 真正的清理由 commands::app::prepare_exit 在独立线程执行（不冻结窗口），
                // RunEvent::Exit 仍是最后兜底（幂等）。
                log::info!("[nexus] CloseRequested → 交前端确认（未保存草稿）");
            }
        })
        // 拖入文件夹（快捷方式/桌面入口在 argv 处）：路径只在后端采集，前端判断落点并消费。
        //
        // 为什么是 on_webview_event 而不是 on_window_event：Cargo.toml 启用了 tauri 的
        // `unstable` feature（AI 面板追加子 WebView 需要），此时主窗口的 WebView 是
        // `WindowChild` 而不是 `WindowContent`；tauri-runtime-wry 只对 WindowContent
        // 合成 WindowEvent，WindowChild 的拖放走 WebviewEvent。放进 window handler 会
        // 永远收不到（实测用户拖入文件夹无反应）。
        .on_webview_event(|webview, event| {
            if webview.label() != "main" {
                return;
            }
            if let tauri::WebviewEvent::DragDrop(tauri::DragDropEvent::Drop { paths, position }) = event {
                let dirs: Vec<std::path::PathBuf> = paths.iter().filter(|p| p.is_dir()).cloned().collect();
                if dirs.is_empty() {
                    return;
                }
                log::info!("[nexus] 主窗口拖入目录 {} 个", dirs.len());
                let window = webview.window();
                let scale = window.scale_factor().unwrap_or(1.0);
                crate::commands::app::queue_open_paths_from_drop(
                    window.app_handle(),
                    dirs,
                    position.x / scale,
                    position.y / scale,
                );
            }
        })
        .build(tauri::generate_context!());

    let app = match app {
        Ok(app) => app,
        Err(e) => fatal_startup_error(format!("构建 Nexus 应用失败: {}", e)),
    };

    // 生命周期心跳（ARCH-22）：崩溃判定 / 游离进程认领 / 日志文件自动发现原本**只**由前端的
    // 3 秒轮询驱动——而 WebView2/Chromium 对隐藏窗口的 `setInterval` 有节流（后台可降到
    // ≥1 分钟一次），于是窗口最小化期间这三件事一起停摆，症状还是"时好时坏"
    // （任何一次 start/stop 又会顺手纠正）。这里起一个后端线程，把"界面多久问一次"
    // 从**功能正确性**的参数降级为**显示新鲜度**的参数。
    //
    // 2 秒 < 前端的 3 秒轮询：心跳负责推进状态，前端只负责显示。
    {
        let handle = app.handle().clone();
        match std::thread::Builder::new()
            .name("nexus-lifecycle-tick".into())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                // 取不到 state 说明应用正在退出（状态已销毁）→ 安静收摊，不刷日志
                let Some(state) = handle.try_state::<AppState>() else { break };
                state.process_mgr.tick();
            })
        {
            Ok(_) => crate::core::process::LIFECYCLE_TICKER_ALIVE
                .store(true, std::sync::atomic::Ordering::Relaxed),
            Err(e) => log::warn!(
                "[nexus] 生命周期心跳线程启动失败（失败态/认领将退回前端轮询）: {}",
                e
            ),
        }
    }

    // 崩溃自动重启（本地服务）：独立线程做决策，不受前端定时器节流影响。
    // 开机启动器拉起的服务由 runner 自己的监督逻辑负责，两者互不越界。
    crate::commands::process::spawn_auto_restart_thread(app.handle().clone());

    // Exit 是最后的安全网：确保所有资源被释放，子进程被终止
    // cleanup_resources 是幂等的（对空集合 no-op），多次调用安全
    app.run(move |app, event| {
        if let tauri::RunEvent::Exit = event {
            log::info!("[nexus] RunEvent::Exit → 最终清理...");
            if let Some(state) = app.try_state::<AppState>() {
                cleanup_resources(&state);
            }
            // 确保子进程真正退出后再退出进程：轮询而不是固定 sleep——
            // 清理已完成（stop_all 后进程表为空）即可立刻结束，最多等 1500ms；
            // Job Object (KILL_ON_JOB_CLOSE) 是最终兜底
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
            while std::time::Instant::now() < deadline {
                if let Some(state) = app.try_state::<AppState>() {
                    if state.process_mgr.running().is_empty() {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            log::info!("[nexus] RunEvent::Exit → 完成");
        }
    });

    // 只有事件循环**正常返回**才会走到这里（正常关窗 / 系统注销）。
    // 主线程 panic 会从 app.run 里 unwind 出去、直接结束进程，这行不会出现——
    // 它就是"panic 静默退出"与"正常退出"的分界；panic 内容见 panic.log。
    log::info!("[nexus] 事件循环已返回，进程即将结束");
}

#[cfg(test)]
mod navigation_guard_tests {
    use super::{main_navigation_allowed, navigation_allowed};

    /// 守卫放过什么、拦住什么——这条规则写错的两个方向都有代价：
    /// 太松 = 没有守卫；太严 = dev 的 Vite 刷新或 AI 面板直接被拦成白屏。
    #[test]
    fn test_navigation_guard_allows_own_origin_and_loopback_only() {
        let url = |s: &str| s.parse::<tauri::Url>().expect("URL 解析");
        // **打包态的自身来源必须放行**——漏了它就是"界面全白"。
        // Windows 上 wry 用的是 http(s)://tauri.localhost（不是 tauri://localhost），
        // 这一条是发布前复核才补上的：只测 tauri:// 时守卫与测试都"正常"。
        assert!(navigation_allowed(&url("http://tauri.localhost/")));
        assert!(navigation_allowed(&url("https://tauri.localhost/index.html")));
        assert!(navigation_allowed(&url("tauri://localhost/index.html")));
        assert!(navigation_allowed(&url("about:blank")));
        // dev 的 Vite 服务与 AI 面板的 dsh 会话都跑在环回上
        assert!(navigation_allowed(&url("http://localhost:1420/")));
        assert!(navigation_allowed(&url("http://127.0.0.1:49152/?token=x")));
        assert!(
            navigation_allowed(&url("http://[::1]:1420/")),
            "IPv6 环回同样要放行（host_str 带方括号）"
        );
        // 外部站点：一律拦（链接走 plugin-shell 交给系统浏览器，不经界面内导航）
        assert!(!navigation_allowed(&url("https://example.com/")));
        assert!(!navigation_allowed(&url("http://localhost.evil.com/")));
        // 欺骗性写法：环回不是 host，或协议不是 http(s)
        assert!(!navigation_allowed(&url("https://127.0.0.1.evil.com/")));
        assert!(!navigation_allowed(&url("file:///C:/Windows/System32/calc.exe")));
    }

    /// 审计 S-11：主窗口不放行环回任意端口（旧口径会把本机任意服务页面导航进主窗口）
    #[test]
    fn test_main_window_navigation_is_limited_to_dev_port_and_own_origin() {
        let url = |s: &str| s.parse::<tauri::Url>().expect("URL 解析");
        assert!(main_navigation_allowed(&url("http://tauri.localhost/")));
        assert!(main_navigation_allowed(&url("tauri://localhost/index.html")));
        assert!(main_navigation_allowed(&url("about:blank")));
        assert!(main_navigation_allowed(&url("http://localhost:1420/")));
        assert!(main_navigation_allowed(&url("http://127.0.0.1:1420/")));
        assert!(main_navigation_allowed(&url("http://[::1]:1420/")));
        assert!(!main_navigation_allowed(&url("http://127.0.0.1:49152/?token=x")));
        assert!(!main_navigation_allowed(&url("http://localhost:8080/")));
        assert!(!main_navigation_allowed(&url("http://[::1]:1421/")));
        assert!(!main_navigation_allowed(&url("https://example.com/")));
    }
}
