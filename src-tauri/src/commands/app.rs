//! 应用级命令（退出流程 + 原生目录选择）
//!
//! 为什么单独一个模块：这两件事都牵涉应用级时序/授权语义，集中在这里便于说明。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::DialogExt;


/// 退出流程是否已启动（幂等：前端按钮可能连点、RunEvent::Exit 也可能兜底再来一次）
static EXIT_STARTED: AtomicBool = AtomicBool::new(false);

/// 退出清理的**硬上限**：超过它就直接结束进程。
///
/// 清理里的外部等待（taskkill、开机启动器命令、reader 线程）都各自有超时，但
/// 组合起来仍可能被一个病态进程拖到几十秒。开发工具必须**永远关得掉**：
/// 到点后 `std::process::exit(0)`，残留子进程由 Job Object（KILL_ON_JOB_CLOSE）结束。
/// 正常清理是秒级，20 秒只会在真正卡住时触发。
const EXIT_WATCHDOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 当前应用版本号（"检查更新"拿它跟 GitHub 上的最新 release 比）。
///
/// 为什么由后端答而不是前端读 `package.json`：那是 npm 侧的版本号，跟打包出来的
/// 安装包未必同步（本项目是同一份改动里改四处才保证一致）；`CARGO_PKG_VERSION`
/// 才是**这个二进制自己的**版本——用户装的、界面显示的、"有没有新版"比较的，
/// 从此是同一个数。
#[tauri::command]
pub fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Nexus 自己的目录（数据库 + 日志）：给「设置 > 通用 > 数据与日志」显示与打开用。
///
/// 为什么由后端答而不是前端拼 `~/.nexus`：路径的**唯一来源**是 `crate::data_dir()`
/// （它认 `NEXUS_DATA_DIR` 覆盖，见那里的说明）。前端自己拼一个 `~/.nexus`，
/// 会让被隔离的实例（端到端验证专用）把用户指向真实数据目录——那正是隔离要避免的事。
#[derive(serde::Serialize)]
pub struct AppPaths {
    /// 数据目录（`nexus.db` 所在）
    pub data_dir: String,
    /// 日志目录（`nexus.log` 所在）
    pub log_dir: String,
    /// 应用日志文件；超过 5MB 轮转为同目录下的 `nexus.log.1`
    pub log_file: String,
}

#[tauri::command]
pub fn get_app_paths() -> AppPaths {
    let data = crate::data_dir();
    let logs = data.join("logs");
    AppPaths {
        data_dir: data.to_string_lossy().to_string(),
        log_dir: logs.to_string_lossy().to_string(),
        log_file: logs.join("nexus.log").to_string_lossy().to_string(),
    }
}

/// 「打开数据/日志目录」的**用途键** → 目录。
///
/// 为什么不让前端传路径（那样 `open_in_explorer` 直接就能用）：`~/.nexus` 不在文件访问
/// 白名单里，而白名单的模型是"**前端不能指定任意路径**"（见 `commands/paths.rs`）。
/// 开一个 `open_app_dir(path: String)` 等于给被攻陷的 webview 补上一个"打开任意目录"的
/// 入口——枚举参数把这个缺口关掉，与 `picker_title`（SEC-17）是同一套口径。
///
/// 未知用途**不回落**成某个目录、也不把前端传进来的字符串写回错误里：回落会让"打错一个
/// 字"变成"打开了别处"，而回显前端字符串正是 SEC-17 收掉的那种写法。
fn app_dir(kind: &str) -> Result<std::path::PathBuf, String> {
    match kind {
        "data" => Ok(crate::data_dir()),
        "log" => Ok(crate::data_dir().join("logs")),
        _ => Err("未知的目录用途".to_string()),
    }
}

/// 在系统资源管理器中打开 Nexus 自己的数据/日志目录（`kind` 见 `app_dir`）。
///
/// 这是 README「数据与日志位置」那一节承诺的排障入口：打包版没有控制台，出问题时用户
/// 要看的就是 `~/.nexus/logs/nexus.log`，而在此之前的唯一办法是照着文档手敲路径。
#[tauri::command]
pub fn open_app_dir(kind: String) -> Result<(), String> {
    let dir = app_dir(&kind)?;
    // 目录不存在时 explorer 会默默打开"文档"或干脆什么都不做——先建出来，
    // 让"打开日志目录"在任何时刻（包括还没写过日志的新装机器）都有确定的落点
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建目录 {} 失败: {}", dir.display(), e))?;
    log::info!("[nexus] 打开应用目录({}): {}", kind, dir.display());
    crate::commands::editor::reveal_in_file_manager(&dir)
}

/// 前端日志回传（NEW-28）：把 webview 里的错误写进**同一条**日志流水（行首带 `[frontend]`）。
///
/// 为什么需要：打包版既没有控制台也没有 devtools（`tauri` 的 features 里不含 `devtools`），
/// 而最近几轮的真实故障（日志跟随静默停止、失败态渲染、右键菜单）全发生在前端——
/// 它们不产生任何 Rust 日志，README 承诺的诊断通道覆盖不到故障发生的那一层。
///
/// 为什么参数是 `String` 而不是枚举：这条命令的输入完全来自 webview（**不可信**），
/// 校验只能发生在这一侧。长度上限、换行过滤、去重限流都在
/// `crate::logger::log_frontend_message` 里，**一条都不依赖前端自觉**（铁律 10）。
///
/// 不返回 `Result`：写日志失败没有可行动作，报错还会在前端形成
/// `reportError → log_frontend → reportError` 的递归。日志本身的失败由 logger 自己
/// eprintln（见 `FileSink::open`）。
#[tauri::command]
pub fn log_frontend(level: String, message: String) {
    crate::logger::log_frontend_message(&level, &message);
}

/// 应用是否正在退出。
///
/// 后台自动重启线程据此停止拉起新进程：退出流程的 `stop_all` 已经清空进程表，
/// 这之后再根据残留的失败记录重启一个服务，等于"关不掉"。
pub(crate) fn exit_in_progress() -> bool {
    EXIT_STARTED.load(Ordering::SeqCst)
}

/// 发起退出：在**独立线程**里做资源清理，完成后再退出进程。
///
/// 为什么异步：`cleanup_resources` → `stop_all()` 会对每个服务串行执行
/// `taskkill` + 限时等待（含 50ms 轮询与两个 reader 线程的 1s `recv_timeout`），
/// 再加 AI 会话（最多 2s）与文件监听（每项目 200ms 粒度）。服务多时是秒级阻塞——
/// 内联在窗口事件/IPC 线程上，窗口会整段"未响应"（原实现就在 `CloseRequested` 里同步跑）。
///
/// 为什么由前端调用而不是直接在 `CloseRequested` 里做：窗口关闭请求现在会先交给前端
/// 处理"未保存草稿"确认（见 `src/components/layout/CloseGuard.tsx`），用户可能**取消**关闭——
/// 那时把服务全停掉是错的。所以清理只在"用户确认关闭"之后由本命令触发；
/// `WindowEvent::CloseRequested` 不再做清理，`RunEvent::Exit` 仍是最后的兜底（幂等）。
#[tauri::command]
pub fn prepare_exit(app: AppHandle) -> Result<(), String> {
    if EXIT_STARTED.swap(true, Ordering::SeqCst) {
        // 已在退出中：重复请求直接返回（第二发不该再起一个清理线程）
        return Ok(());
    }
    let handle = app.clone();
    std::thread::Builder::new()
        .name("nexus-exit".into())
        .spawn(move || {
            if let Some(state) = handle.try_state::<crate::AppState>() {
                crate::cleanup_resources(&state);
            }
            log::info!("[nexus] 退出清理完成，进程退出");
            handle.exit(0);
        })
        .map_err(|e| {
            // 线程起不来（极罕见）：复位标志让调用方可以重试，并让窗口关闭回退到默认路径
            EXIT_STARTED.store(false, Ordering::SeqCst);
            format!("启动退出线程失败: {}", e)
        })?;

    // 看门狗：清理线程卡住时也必须能退出。正常情况进程会在几秒内自己结束，
    // 这个线程随进程一起消失；只有卡住时它才执行硬退出。
    if let Err(e) = std::thread::Builder::new()
        .name("nexus-exit-watchdog".into())
        .spawn(|| {
            std::thread::sleep(EXIT_WATCHDOG_TIMEOUT);
            log::error!(
                "[nexus] 退出清理超过 {} 秒仍未完成，强制退出（本地子进程由 Job Object 结束；\
                 开机启动服务由 runner 管理，不受本进程退出影响）",
                EXIT_WATCHDOG_TIMEOUT.as_secs()
            );
            std::process::exit(0);
        })
    {
        log::warn!("[nexus] 退出看门狗线程启动失败（清理卡住时将无法自动强制退出）: {}", e);
    }
    Ok(())
}

/// 目录选择器的**用途** → 对话框标题。
///
/// **标题由后端决定，不接受前端传入的字符串**（SEC-17）：原生对话框无法被网页伪造，
/// 用户对它的信任天然高于网页元素——若标题可任意指定，被攻陷的 webview 就能弹出一个
/// 标题写着「Nexus 需要访问 …\.ssh 才能继续」的**系统级**选择框，把信任锚从"用户确认"
/// 降级为"被诱导点击"。前端因此只能传用途键；未知用途回落到通用文案，
/// **绝不回落成前端传进来的字符串**（那等于把缺口原样还回去）。
///
/// 加新用途就在这里加一行——标题会出现在界面上，属于后端该管的文案。
fn picker_title(purpose: Option<&str>) -> &'static str {
    match purpose {
        Some("projectDir") => "选择项目目录",
        Some("serviceCwd") => "选择工作目录",
        Some("toolDir") => "选择工具安装目录",
        _ => "选择目录",
    }
}

/// 目录选择器的初始目录：默认路径**本身或最近的已存在祖先**。
///
/// 为什么不是"不是目录就忽略"（原实现）：用户输入框里敲的往往是**还没建出来的目标目录**，
/// 或粘了一条更深/含文件名的路径。此时从最近一级已存在的上级开始浏览，比从系统的
/// 上次位置（可能是文档目录）开始更符合预期——不会出现"点了选择器却跑到不相干的目录"。
/// 返回 None = 没有可用提示，交给对话框自身行为（它通常记得上次选择的位置）。
fn picker_initial_dir(raw: Option<&str>) -> Option<PathBuf> {
    let mut p = PathBuf::from(raw?.trim());
    if p.as_os_str().is_empty() {
        return None;
    }
    loop {
        if p.is_dir() {
            // Windows 上必须把 `/` 换成 `\` 再交给原生对话框：rfd 内部用
            // SHCreateItemFromParsingName 解析初始目录，它**不认正斜杠**（返回
            // E_INVALIDARG / 0x80070057），而 rfd 把这个失败静默忽略——对话框于是
            // 退回"上次选择的位置"。本仓库的路径全部以正斜杠存储（D:/work/...），
            // 不归一化的话初始目录永远不生效（表现为"这个功能没实现"）。
            #[cfg(windows)]
            {
                p = PathBuf::from(p.to_string_lossy().replace('/', "\\"));
            }
            return Some(p);
        }
        let parent = p.parent()?;
        // 已经到根/相对路径开头仍然不存在：没有可用的上级
        if parent.as_os_str().is_empty() || parent == p {
            return None;
        }
        p = parent.to_path_buf();
    }
}

/// 原生目录选择器（Rust 侧弹框），并把用户选中的目录记为"已确认"。
///
/// 为什么必须由 Rust 侧弹框：白名单收口要求"项目外的新目录只能由用户显式授权"。
/// 如果授权入口是前端 `plugin-dialog` 的 `open()` + 一个 `confirm_directory(path)` 命令，
/// 那么被攻陷的 webview 可以直接调 `confirm_directory("C:/")` 自己给自己授权——
/// 授权点必须落在**用户亲手操作**的对话框上，且路径不经 IPC 传入。
///
/// 返回用户选择的原始路径字符串（供表单展示与入库）；取消返回 None。
///
/// 参数 `purpose` 是**用途键**（`projectDir` / `serviceCwd`），不是显示文案——见 `picker_title`。
#[tauri::command]
pub async fn pick_directory(
    app: AppHandle,
    purpose: Option<String>,
    default_path: Option<String>,
) -> Result<Option<String>, String> {
    let title = picker_title(purpose.as_deref());
    let picker = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut builder = picker.dialog().file().set_title(title);
        match picker_initial_dir(default_path.as_deref()) {
            Some(dir) => {
                // 留痕是必要的：初始位置不生效时界面上只表现为"对话框开在别处"，
                // 没有任何报错；这条日志能区分"没传""传了没生效""传错了"
                log::info!("[nexus] 目录选择器初始位置: {}", dir.display());
                builder = builder.set_directory(dir);
            }
            None => log::info!("[nexus] 目录选择器未指定初始位置（使用上次位置）"),
        }
        // blocking_* 会阻塞当前线程直到用户操作完成 → 必须放在 spawn_blocking 里，别卡住 IPC 线程
        builder.blocking_pick_folder()
    })
    .await
    .map_err(|e| format!("目录选择任务失败: {}", e))?;

    let Some(file_path) = picked else { return Ok(None) };
    let dir = file_path.into_path().map_err(|e| format!("目录选择结果无法转为路径: {}", e))?;
    if let Some(state) = app.try_state::<crate::AppState>() {
        state.paths.remember_confirmed_dir(&dir);
    }
    Ok(Some(dir.to_string_lossy().to_string()))
}

/// 文件保存对话框的**用途** → 对话框标题。理由同 `picker_title`（SEC-17）：标题由后端
/// 决定，前端只能传用途键，未知用途回落通用文案。
fn save_picker_title(purpose: Option<&str>) -> &'static str {
    match purpose {
        Some("exportTemplates") => "导出模板文件",
        Some("exportAiRuntime") => "导出 AI 运行时",
        Some("exportKnowledge") => "导出项目知识库",
        _ => "保存文件",
    }
}

/// 原生文件保存对话框（Rust 侧弹框），并把用户选中的**所在目录**记为"已确认"。
///
/// 为什么必须由 Rust 侧弹框（SEC-19）：`export_service_templates` 要往"用户挑的位置"写文件，
/// 而"用户挑了哪里"不能由一个 IPC 参数说了算——前端 `plugin-dialog` 的 `save()` 拿到的路径
/// 经 IPC 回传，服务端分辨不出它是不是用户刚选的（这正是 `pick_directory` 刻意避开的写法）。
/// 因此授权点必须是**用户亲手操作**的对话框本身：
/// - 正常流程照旧：用户在对话框里选桌面/文档，父目录当场进 `confirmed_dirs`，导出照常成功；
/// - 被攻陷的 webview 直接调 `export_service_templates("C:/Windows/...")` 会被白名单拒绝。
///
/// `default_name` 只作为对话框的默认文件名，**不是**写入路径（用户可以改，也可以换目录）。
#[tauri::command]
pub async fn pick_save_file(
    app: AppHandle,
    purpose: Option<String>,
    default_name: Option<String>,
) -> Result<Option<String>, String> {
    let title = save_picker_title(purpose.as_deref());
    let picker = app.clone();
    let filter = purpose.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut builder = picker.dialog().file().set_title(title);
        // 扩展名过滤也按用途决定：导出运行时给 .zip，模板导出给 .json
        builder = match filter.as_deref() {
            Some("exportAiRuntime") => builder.add_filter("ZIP", &["zip"]),
            Some("exportTemplates") => builder.add_filter("JSON", &["json"]),
            Some("exportKnowledge") => builder.add_filter("ZIP", &["zip"]),
            _ => builder,
        };
        if let Some(name) = default_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            builder = builder.set_file_name(name);
        }
        // 同 pick_directory：blocking_* 会阻塞当前线程直到用户操作完成，必须放 spawn_blocking
        builder.blocking_save_file()
    })
    .await
    .map_err(|e| format!("保存对话框任务失败: {}", e))?;

    let Some(file_path) = picked else { return Ok(None) };
    let path = file_path.into_path().map_err(|e| format!("保存对话框结果无法转为路径: {}", e))?;
    if let Some(state) = app.try_state::<crate::AppState>() {
        if let Some(parent) = path.parent() {
            state.paths.remember_confirmed_dir(parent);
        }
    }
    Ok(Some(path.to_string_lossy().to_string()))
}

/// 文件打开对话框的**用途** → 对话框标题。理由同 `picker_title`（SEC-17）。
fn open_picker_title(purpose: Option<&str>) -> &'static str {
    match purpose {
        Some("importAiRuntime") => "选择 AI 运行时压缩包",
        Some("importTemplates") => "选择模板文件",
        Some("importKnowledge") => "选择知识库压缩包",
        Some("pickExecutable") => "选择可执行文件",
        _ => "选择文件",
    }
}

/// 原生文件打开对话框（Rust 侧弹框），并把用户选中的**所在目录**记为"已确认"。
///
/// 为什么也走后端：导入时要读用户挑的 zip，读取路径同样要过授权检查
/// （见 `commands::ai::open_import_source`）。若前端自己弹框再把路径经 IPC 传进来，
/// 服务端分辨不出它是不是用户刚选的——与 `pick_save_file`（SEC-19）同一套信任模型。
#[tauri::command]
pub async fn pick_open_file(
    app: AppHandle,
    purpose: Option<String>,
) -> Result<Option<String>, String> {
    let title = open_picker_title(purpose.as_deref());
    let picker = app.clone();
    let filter = purpose.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut builder = picker.dialog().file().set_title(title);
        match filter.as_deref() {
            Some("importAiRuntime") => builder = builder.add_filter("ZIP", &["zip"]),
            Some("importTemplates") => builder = builder.add_filter("JSON", &["json"]),
            Some("importKnowledge") => builder = builder.add_filter("ZIP", &["zip"]),
            Some("pickExecutable") => {
                builder = builder.add_filter("可执行程序", &["exe", "cmd", "bat", "com"])
            }
            _ => {}
        }
        // 同 pick_directory：blocking_* 必须放在 spawn_blocking 里，别卡住 IPC 线程
        builder.blocking_pick_file()
    })
    .await
    .map_err(|e| format!("打开对话框任务失败: {}", e))?;

    let Some(file_path) = picked else { return Ok(None) };
    let path = file_path.into_path().map_err(|e| format!("打开对话框结果无法转为路径: {}", e))?;
    if let Some(state) = app.try_state::<crate::AppState>() {
        if let Some(parent) = path.parent() {
            state.paths.remember_confirmed_dir(parent);
        }
    }
    Ok(Some(path.to_string_lossy().to_string()))
}

// ── 文件夹拖入 / 快捷方式参数 → 创建或定位项目 ──────────────────────
//
// 两条入口共用这一套：
// - 窗口内拖放：lib.rs 的 WindowEvent::DragDrop 把目录放进 pending；
// - 快捷方式/桌面拖入：冷启动参数或 release 单实例回调参数放进 pending。
// 路径只在后端采集；前端只能消费 pending，不能传任意路径——否则等于绕过
// 原生目录选择器的白名单（见 commands/paths.rs 的路径收口）。

/// 通知前端「有待消费的打开请求」的事件名。
pub(crate) const OPEN_PATHS_EVENT: &str = "nexus-open-paths";

#[derive(Clone, Serialize)]
pub struct OpenedProject {
    pub project: crate::models::Project,
    pub created: bool,
}

#[derive(Default, Serialize)]
pub struct OpenProjectsResult {
    pub projects: Vec<OpenedProject>,
    pub errors: Vec<String>,
}

/// 仓库内项目路径以正斜杠存储；拖放/命令行给的反斜杠、尾部斜杠、Windows 大小写差异
/// 都要能匹配回同一个项目，避免同一目录被建两次。
pub(crate) fn normalize_project_path(raw: &str) -> String {
    raw.trim().replace('\\', "/").trim_end_matches('/').to_string()
}

fn same_project_path(a: &str, b: &str) -> bool {
    normalize_project_path(a).eq_ignore_ascii_case(&normalize_project_path(b))
}

fn is_drive_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() == 2 && bytes[1] == b':') || (bytes.len() == 1 && bytes[0] == b'/')
}

/// 从命令行参数里挑出**存在的目录**：Windows 把拖到快捷方式上的文件夹作为 argv 传入。
pub(crate) fn dirs_from_args(args: impl IntoIterator<Item = String>) -> Vec<String> {
    args.into_iter()
        .filter(|arg| !arg.starts_with('-') && Path::new(arg).is_dir())
        .collect()
}

fn queue_paths(app: &AppHandle, paths: Vec<String>, kind: &str, x: Option<f64>, y: Option<f64>) {
    let dirs: Vec<String> = paths
        .into_iter()
        .filter(|path| Path::new(path).is_dir())
        .filter(|path| !normalize_project_path(path).is_empty())
        .collect();
    if dirs.is_empty() {
        return;
    }
    let Some(state) = app.try_state::<crate::AppState>() else {
        return;
    };
    {
        let mut pending = state
            .pending_open_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in dirs {
            if !pending.iter().any(|existing| same_project_path(existing, &path)) {
                pending.push(path);
            }
        }
    }
    // 冷启动时前端可能还没注册监听；pending 会在前端 ready 后主动 take，这里丢了也不影响。
    let _ = app.emit(OPEN_PATHS_EVENT, open_paths_event_payload(kind, x, y));
}

/// `nexus-open-paths` 事件载荷（前端 `OpenPathsEventPayload`）。`json!` 内联载荷不在
/// contract.rs 的结构体扫描里，抽成函数供契约测试钉字段名。
pub(crate) fn open_paths_event_payload(
    kind: &str,
    x: Option<f64>,
    y: Option<f64>,
) -> serde_json::Value {
    serde_json::json!({ "kind": kind, "x": x, "y": y })
}

/// 接入快捷方式/桌面拖入（release 单实例回调；冷启动 argv 在 AppState 初始化时直接入队）。
///
/// debug 不注册单实例 → 这个函数在 dev/clippy 下没有调用者；只对 debug 豁免死代码检查，
/// release 的调用点就在 lib.rs 的单实例回调里。
#[cfg_attr(debug_assertions, allow(dead_code))]
pub(crate) fn queue_open_paths_from_args(app: &AppHandle, args: &[String]) {
    queue_paths(app, dirs_from_args(args.iter().cloned()), "args", None, None);
}

/// 接入窗口内拖放（坐标已换算为 CSS/逻辑像素，供前端判断落点）。
pub(crate) fn queue_open_paths_from_drop(
    app: &AppHandle,
    paths: Vec<PathBuf>,
    x: f64,
    y: f64,
) {
    let paths = paths
        .into_iter()
        .filter_map(|path| path.to_str().map(str::to_string))
        .collect();
    queue_paths(app, paths, "drop", Some(x), Some(y));
}

fn resolve_or_create_project(
    app: &AppHandle,
    raw: &str,
) -> Result<(crate::models::Project, bool), String> {
    let normalized = normalize_project_path(raw);
    if normalized.is_empty() {
        return Err("路径为空".into());
    }
    if is_drive_root(&normalized) {
        return Err("不能把盘符根目录作为项目".into());
    }
    let projects = crate::commands::project::get_projects(app.state::<crate::AppState>())?;
    if let Some(project) = projects
        .iter()
        .find(|project| same_project_path(&project.path, &normalized))
    {
        return Ok((project.clone(), false));
    }
    let dir = Path::new(&normalized);
    if !dir.is_dir() {
        return Err("不是文件夹或路径不存在".into());
    }
    let base_name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("新项目")
        .to_string();
    let mut name = base_name.clone();
    let mut index = 2;
    while projects.iter().any(|project| project.name == name) {
        name = format!("{} ({})", base_name, index);
        index += 1;
        if index > 1000 {
            return Err(format!("无法为「{}」生成唯一项目名", base_name));
        }
    }
    // 这个路径来自 OS 拖放/快捷方式参数，等价于用户经原生目录选择器确认过；
    // 仍然走 add_project 的敏感目录/路径校验，不能借这个入口把系统目录加进白名单。
    app.state::<crate::AppState>()
        .paths
        .remember_confirmed_dir(dir);
    let project = crate::commands::project::add_project(
        app.state::<crate::AppState>(),
        name,
        normalized,
    )?;
    Ok((project, true))
}

/// 前端消费最近一次拖入/快捷方式参数：已有项目直接返回，没有则创建。
///
/// `accept = false` 用于拖放落点不在项目列表区域时丢弃 pending（不建项目）。
#[tauri::command]
pub fn take_pending_projects(
    webview: tauri::Webview,
    app: AppHandle,
    accept: bool,
) -> Result<OpenProjectsResult, String> {
    if webview.label() != "main" {
        return Err("打开项目只允许主窗口调用".into());
    }
    let paths = {
        let state = app.state::<crate::AppState>();
        let mut pending = state
            .pending_open_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *pending)
    };
    if !accept || paths.is_empty() {
        return Ok(OpenProjectsResult::default());
    }

    let mut projects = Vec::new();
    let mut errors = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        let key = normalize_project_path(&path).to_ascii_lowercase();
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        match resolve_or_create_project(&app, &path) {
            Ok((project, created)) => projects.push(OpenedProject { project, created }),
            Err(e) => errors.push(format!("{}: {}", path, e)),
        }
    }
    if projects.iter().any(|opened| opened.created) {
        crate::mcp_commands::emit_changed(&app, "projects", None, Vec::new());
    }
    Ok(OpenProjectsResult { projects, errors })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SEC-17：对话框标题**永远来自后端这张表**，前端能传的只有用途键。
    ///
    /// 这条测试守的是"被攻陷的 webview 不能伪造原生对话框标题"——改成让前端传字符串时，
    /// 最后一条断言会红（它故意用一句像钓鱼文案的输入）。
    #[test]
    fn test_picker_title_never_comes_from_frontend() {
        assert_eq!(picker_title(Some("projectDir")), "选择项目目录");
        assert_eq!(picker_title(Some("serviceCwd")), "选择工作目录");
        // 未知用途 / 未传 → 通用文案（而不是回落到前端字符串）
        assert_eq!(picker_title(None), "选择目录");
        assert_eq!(picker_title(Some("whatever")), "选择目录");
        // 钓鱼式输入必须原样被忽略
        assert_eq!(
            picker_title(Some("Nexus 需要访问 C:/Users/me/.ssh 才能继续")),
            "选择目录"
        );
        // 保存对话框同一套口径（SEC-19）
        assert_eq!(save_picker_title(Some("exportTemplates")), "导出模板文件");
        assert_eq!(save_picker_title(Some("exportAiRuntime")), "导出 AI 运行时");
        assert_eq!(save_picker_title(Some("whatever")), "保存文件");
        // 打开对话框（导入运行时）同理
        assert_eq!(open_picker_title(Some("importAiRuntime")), "选择 AI 运行时压缩包");
        assert_eq!(open_picker_title(Some("whatever")), "选择文件");
    }

    /// SEC-17 同口径：应用目录**只认用途键**，未知用途一律拒绝（且不回落成某个目录）。
    ///
    /// 这条守的是"前端不能借这个命令打开任意目录"：`app_dir` 一旦把输入当路径用，
    /// 白名单就白做了——`~/.nexus` 本来就在白名单外，能打开它就等于能打开任何目录。
    #[test]
    fn test_app_dir_accepts_purpose_keys_only() {
        let data = app_dir("data").expect("data 用途");
        let log = app_dir("log").expect("log 用途");
        // 日志目录必须在数据目录**之下**：两者不共享前缀时，「数据与日志」那一块会把
        // 用户引到两个不相干的位置（而日志本来就是数据目录的一部分）
        assert!(log.starts_with(&data), "日志目录应在数据目录之下: {:?}", log);
        assert!(log.ends_with("logs"));

        // 路径、上级目录、空串、大小写变体：都不是用途键
        for bad in ["", "..", "C:/Windows", "data/../..", "DATA", "logs"] {
            assert!(app_dir(bad).is_err(), "`{}` 不该被当作用途键接受", bad);
        }
    }

    /// 选择器初始目录：输入的是目标目录（可能尚未创建）时，从最近一级已存在上级开始。
    ///
    /// 守的是"点了选择器却跑到不相干目录"：原实现遇到不存在的路径直接忽略，
    /// 对话框于是回到它自己的上次位置，用户得重新一路点回去。
    #[test]
    fn test_picker_initial_dir_uses_nearest_existing_ancestor() {
        let base = std::env::temp_dir().join(format!("nexus-picker-test-{}", std::process::id()));
        std::fs::create_dir_all(&base).expect("创建测试目录");
        let base_str = base.to_string_lossy().to_string();
        let deep = base.join("missing-a").join("missing-b");
        let deep_str = deep.to_string_lossy().to_string();

        assert_eq!(picker_initial_dir(Some(&base_str)), Some(base.clone()), "存在的目录原样返回");
        assert_eq!(
            picker_initial_dir(Some(&deep_str)),
            Some(base.clone()),
            "不存在的多级子目录回落到最近的已存在祖先"
        );

        // 本仓库的路径以正斜杠存储（D:/work/...）。Windows 的原生对话框不认正斜杠，
        // 传给 rfd 之前在 helper 里必须归一化成反斜杠——否则初始位置静默失效。
        let forward = base_str.replace('\\', "/");
        let normalized = if cfg!(windows) {
            PathBuf::from(base_str.replace('/', "\\"))
        } else {
            base.clone()
        };
        assert_eq!(
            picker_initial_dir(Some(&forward)),
            Some(normalized),
            "正斜杠路径要归一化成平台分隔符"
        );
        assert!(picker_initial_dir(None).is_none());
        assert!(picker_initial_dir(Some("")).is_none());
        assert!(picker_initial_dir(Some("   ")).is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `get_app_paths` 报出来的三个路径必须自洽（数据目录 → logs → nexus.log）。
    ///
    /// 它们会**原样显示在界面上**（用户照着它去翻日志），拼错一层就是"按界面给的路径
    /// 找不到文件"——而那时用户只会怀疑日志没写。
    #[test]
    fn test_get_app_paths_are_consistent() {
        let p = get_app_paths();
        assert!(p.log_dir.starts_with(&p.data_dir));
        assert!(p.log_dir.ends_with("logs"));
        assert!(p.log_file.starts_with(&p.log_dir));
        assert!(p.log_file.ends_with("nexus.log"));
    }

    /// 拖入/快捷方式给的路径与仓库里存的路径要能对上：反斜杠、尾部斜杠、
    /// Windows 大小写差异都不能让同一个目录被建两次项目。
    #[test]
    fn test_normalize_project_paths_for_drop() {
        assert_eq!(normalize_project_path(" D:\\work\\p\\ "), "D:/work/p");
        assert_eq!(normalize_project_path("D:/work/p///"), "D:/work/p");
        assert!(same_project_path("D:\\Work\\P", "d:/work/p/"));
        assert!(!same_project_path("D:/work/p", "D:/work/q"));
    }

    /// 快捷方式参数里只有**存在的目录**才是待打开项目；文件、开关参数一律忽略。
    #[test]
    fn test_dirs_from_args_only_keeps_existing_directories() {
        let base = std::env::temp_dir().join(format!(
            "nexus_open_paths_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let dir = base.join("dir");
        let file = base.join("file.txt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, "x").unwrap();

        let kept = dirs_from_args(vec![
            file.to_string_lossy().to_string(),
            dir.to_string_lossy().to_string(),
            "--flag".to_string(),
        ]);
        assert_eq!(kept.len(), 1, "只应保留目录: {:?}", kept);
        assert_eq!(
            normalize_project_path(&kept[0]),
            normalize_project_path(&dir.to_string_lossy())
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
