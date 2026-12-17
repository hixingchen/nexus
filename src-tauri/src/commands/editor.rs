use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tauri::{Manager, State};
use crate::AppState;

// 平台分支约定（ARCH-10）：本应用只打包 Windows（`tauri.conf.json` 的 `bundle.targets`
// 只有 nsis/msi）。下面 `#[cfg(target_os = "macos" | "linux")]` 的分支是**未参与打包、
// 未经测试**的降级实现；它们**不是**受支持的功能——改 Windows 路径时无需同步维护，
// 也不要据此认为"项目已支持 mac/linux"。
//
// 注意：2.2.0 的 AI 模块（`core::ai` / `core::runtime`）无条件依赖 Windows 专有模块，
// 因此整个 GUI crate 在非 Windows 上**当前并不保证能编译**；Linux 用户请使用独立的
// 无界面服务端版（`src-tauri/linux`，不链接 Tauri）。

/// 在系统终端中打开路径（Windows: 新开 cmd 窗口并定位到目录）
///
/// 与文件读写同口径校验路径：此前该命令不校验，可在任意目录弹出终端
#[tauri::command]
pub fn open_terminal(state: State<AppState>, path: String) -> Result<(), String> {
    state.paths.check_path_allowed(&state.db, &path)?;
    if !std::path::Path::new(&path).is_dir() {
        return Err("路径不是目录".into());
    }
    log::info!("[nexus] 打开终端: {}", path);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_CONSOLE(0x10)：强制新控制台窗口，避免继承父进程（pnpm dev 等）的终端
        // current_dir 直接设置工作目录（不经 shell，路径含空格/特殊字符都安全），
        // cmd /K 启动后即停留在该目录，避免 start /D 或 cd /d 的引号嵌套错乱
        std::process::Command::new("cmd")
            .current_dir(&path)
            .creation_flags(0x00000010)
            .arg("/K")
            .spawn()
            .map_err(|e| format!("打开终端失败: {}", e))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-a").arg("Terminal").arg(&path)
            .spawn()
            .map_err(|e| format!("打开终端失败: {}", e))?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("x-terminal-emulator")
            .arg("--working-directory").arg(&path)
            .spawn()
            .map_err(|e| format!("打开终端失败: {}", e))?;
    }
    Ok(())
}

/// Windows：explorer.exe 的「定位到这个文件」参数。
///
/// **引号只包路径**（`/select,"<完整路径>"`），不能把整串交给 `Command::arg` —— 那正是原来的
/// bug：路径里一旦有空格（`第01章 计算机系统概述.md` 这种），Rust 会按标准规则给**整个参数**
/// 加引号，得到 `"/select,C:\...\第01章 计算机系统概述.md"`；而 explorer 要求开关在引号
/// **外面**，它认不出这种形式，于是退回去打开默认位置（「文档」）。用户的现场就是这样：
/// 点「在资源管理器中打开」，弹出来的是 `C:\Users\<用户>\Documents`——
/// 而路径里没有空格的文件看着一切正常，因为那时根本不会加引号。
///
/// 路径含 `"` 时返回 `None`（Windows 文件名不允许它，但路径也可能来自环境变量）：
/// 调用方据此降级为"打开所在目录"，而不是拼出一条 explorer 会误解的命令行。
///
/// `cfg` 与它唯一的调用点一致：调用点在 `reveal_in_file_manager` 的 Windows 分支里，
/// 不门控的话非 Windows 上它是死代码（`dead_code` 警告），而本文件开头那条约定
/// （ARCH-10）保留 mac/linux 分支的目的正是让非 Windows 上 `cargo check` 干净通过。
#[cfg(target_os = "windows")]
fn explorer_select_arg(win_path: &str) -> Option<String> {
    if win_path.contains('"') {
        return None;
    }
    Some(format!("/select,\"{}\"", win_path))
}

/// 在系统文件管理器里定位一个路径（文件＝打开所在目录并选中它；目录＝直接打开）。
///
/// **调用方负责先确认这个路径该不该打开**（白名单校验 / 目录已建出来），这里只负责拉起
/// 资源管理器——所以它是 `pub(crate)` 而不是命令，不接受来自前端的路径。
///
/// 为什么抽成一个函数（ARCH-30）：白名单**外**的路径也要走同一个动作——`~/.nexus` 的
/// 数据目录与日志目录（见 `commands/app.rs::open_app_dir`，那里的"打开日志目录"是 README
/// 承诺的排障入口）。两处各写一份的话，`NoDefaultCurrentDirectoryInExePath` 这个收口口径
/// 迟早只改一处——SEC-14 就是这么漏掉 `java`/`taskkill` 的，而 GUARD-1 正是为这件事立的。
pub(crate) fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        // Windows: 直接调用 explorer.exe（不经 cmd，避免 %VAR% 展开和 & | ^ 元字符注入）。
        // 注意：文件场景必须传完整文件路径——/select,<目录> 会让 explorer 打开该目录的父级（少一层）
        let win_path = path.to_string_lossy().replace('/', "\\");
        let mut cmd = std::process::Command::new("explorer.exe");
        // 跳过"当前目录优先"的可执行文件搜索（SEC-14 同口径）：explorer 是我们自己拉起的
        // 系统工具、不承载用户 shell。不加这一行，Nexus 的工作目录里放一个 explorer.exe
        // 就会被执行（工作目录可能是刚打开的那个不可信仓库）。
        // 关于"env 会被子进程继承"：Explorer 已在运行时我们拉起的这个只是转发请求后退出，
        // 环境变量随之消失；真由它当 shell 的场合，双击启动用的是完整路径，不受影响。
        cmd.env("NoDefaultCurrentDirectoryInExePath", "1");
        if path.is_dir() {
            // 单个路径作为参数时，`arg` 的标准转义正是对的（含空格会被正确包进引号）
            cmd.arg(&win_path);
        } else if let Some(arg) = explorer_select_arg(&win_path) {
            // **必须用 `raw_arg`**：这里的引号已经按 explorer 的语法拼好了，
            // 再经一次 `arg` 的标准转义就会变成 `"/select,..."`（见 `explorer_select_arg`）
            cmd.raw_arg(arg);
        } else {
            // 路径里有 explorer 表达不了的字符：降级为打开所在目录（与 mac/linux 分支同行为）
            let parent = path.parent().unwrap_or(path).to_string_lossy().replace('/', "\\");
            cmd.arg(parent);
        }
        cmd.spawn()
            .map_err(|e| format!("打开资源管理器失败: {}", e))?;
    }
    #[cfg(target_os = "macos")]
    {
        // mac 没有"选中文件"的等价能力，文件退化为打开所在目录
        let target = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| path.to_path_buf())
        };
        std::process::Command::new("open")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("打开 Finder 失败: {}", e))?;
    }
    #[cfg(target_os = "linux")]
    {
        // linux 同理，退化为打开所在目录
        let target = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| path.to_path_buf())
        };
        std::process::Command::new("xdg-open")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("打开文件管理器失败: {}", e))?;
    }
    Ok(())
}

/// 在系统资源管理器中打开路径
///
/// 与文件读写同口径校验路径：此前该命令不校验，可打开任意路径（含把任意文件路径写进系统剪贴板场景）
#[tauri::command]
pub fn open_in_explorer(state: State<AppState>, path: String) -> Result<(), String> {
    state.paths.check_path_allowed(&state.db, &path)?;
    log::info!("[nexus] 打开资源管理器: {}", path);
    reveal_in_file_manager(&PathBuf::from(&path))
}

/// 取固定路径前缀（`\\?\`）之外的可变部分。
///
/// `GetFinalPathNameByHandleW` 返回的是 verbatim 形式（`\\?\C:\...`），而 ShellExecute
/// 面向的是普通 Win32 路径：把 verbatim 形式交给它，部分默认程序会找不到文件。
/// 只剥 **盘符路径** 与 **UNC 路径** 的前缀：`\\?\Volume{...}` 这类卷 GUID 路径剥掉后
/// 不再合法，原样保留（打不开时由错误提示说清楚，而不是悄悄换成另一个路径）。
#[cfg(target_os = "windows")]
fn shell_visible_path(real: &Path) -> String {
    let s = real.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{}", rest);
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        // 盘符路径形如 `C:\...`：第二个字符必须是冒号，否则是卷 GUID 等形式
        if rest.as_bytes().get(1) == Some(&b':') {
            return rest.to_string();
        }
    }
    s.into_owned()
}

/// `ShellExecuteW` 返回值 ≤32 时的错误说明（微软文档的 SE_ERR_* 表）。
#[cfg(target_os = "windows")]
fn shell_execute_error_message(code: isize) -> &'static str {
    match code {
        0 => "系统内存不足",
        2 => "找不到文件",
        3 => "找不到路径",
        5 => "访问被拒绝",
        26 => "文件被其他程序占用",
        27 => "操作未完成",
        28 => "等待程序响应超时",
        29 => "DDE 调用失败",
        30 => "DDE 忙",
        31 => "没有与该文件类型关联的程序",
        32 => "找不到关联的程序 DLL",
        _ => "系统无法打开该文件",
    }
}

/// 用系统默认程序打开文件（`.doc` 兜底页的「用 Word/WPS 打开」）。
///
/// 安全口径与 `read_file` 相同：先用 `open_verified_file` 做**句柄级**白名单复核，
/// 并在 `ShellExecuteW` 返回前一直持有该句柄——校验与拉起之间没有"路径可以被换掉"的窗口。
/// **不走 `cmd /c start`**：路径里的 `& | ^` 会被 cmd 当元字符解释，形成注入面。
#[tauri::command]
pub fn open_path_with_default_app(state: State<AppState>, path: String) -> Result<(), String> {
    let (guard, real) = state.paths.open_verified_file(&state.db, &path)?;
    #[cfg(target_os = "windows")]
    let target = shell_visible_path(&real);
    #[cfg(not(target_os = "windows"))]
    let target = real.to_string_lossy().to_string();

    log::info!("[nexus] 用系统默认程序打开: {}", target);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let file: Vec<u16> = std::ffi::OsStr::new(&target)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        // 返回值是指针：≤32 表示失败（HINSTANCE 被复用成错误码）
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        drop(guard); // 拉起后再释放：保持句柄到 ShellExecuteW 返回
        let code = result as isize;
        if code <= 32 {
            return Err(format!(
                "无法用系统默认程序打开「{}」：{}（ShellExecuteW 错误 {}）",
                target,
                shell_execute_error_message(code),
                code
            ));
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("无法用系统默认程序打开: {}", e))?;
        drop(guard);
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("无法用系统默认程序打开: {}", e))?;
        drop(guard);
    }
    Ok(())
}

/// 文件信息
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub extension: Option<String>,
}

/// 设置当前项目根路径（安全白名单根之一：另加各服务/模板工作目录，见 allowed_roots）
#[tauri::command]
pub fn set_project_root(state: State<AppState>, path: Option<String>) -> Result<(), String> {
    // 传入路径必须存在且为目录：否则 canonicalize 恒失败 → 所有文件命令被拒（现象与"打不开文件"一致但无解释）。
    // 这里直接给出可诊断的错误，前端已 catch 并记录日志。
    if let Some(root) = path.as_deref() {
        let trimmed = root.trim();
        if trimmed.is_empty() {
            return Err("项目路径为空".into());
        }
        let p = std::path::Path::new(trimmed);
        if !p.is_dir() {
            return Err(format!("项目路径不存在或不是目录: {}", trimmed));
        }
        // 同 add_project：项目根是白名单的根，必须过收口校验（此处路径来自已登记项目，
        // 因此"已登记"这一条即可放行；危险目录仍然被拒绝）
        state.paths.ensure_config_dir_allowed(&state.db, trimmed, "项目路径")?;
    }
    state.paths.set_project_root(path)
}

/// 读取文件大小上限：只读查看放宽到 50MB（大 SQL/日志/bundle 偶尔要看）
const MAX_READ_SIZE: u64 = 50 * 1024 * 1024;
/// 写入大小上限保持 10MB（编辑大文件内存压力大，且几乎无编辑需求）
const MAX_WRITE_SIZE: u64 = 10 * 1024 * 1024;

/// 读取文件响应：is_binary 标记二进制文件（前端转交系统默认程序打开）
#[derive(Debug, Serialize)]
pub struct ReadFileResponse {
    pub content: String,
    pub is_binary: bool,
    pub size: u64,
    /// 原始换行风格（保存时按此写回，避免编辑器规范化换行导致 git 误报变更）
    pub line_ending: String,
    /// 原始编码：'utf8' | 'gb18030' | 'lossy'（保存时按此编码写回，GBK 文件编辑保存后字节不变）。
    /// `lossy` = 两种编码都解不干净（解出了替换字符），保存会被 `write_file` 拒绝
    pub encoding: String,
    /// 文件修改时间（距 UNIX 纪元的毫秒数）。前端保存时原样回传 write_file 的 expected_modified，
    /// 即可检测"打开后被外部修改"并拒绝静默覆盖
    pub modified: Option<u64>,
}

/// UTF-8 严格解码，失败回退 GB18030（GBK 超集，覆盖 Windows 中文环境老项目的 GBK 文件）。
/// 返回 (解码内容, 编码标识)——保存时按原编码写回，保证字节保真。
///
/// 第三种标识 `lossy`：既不是合法 UTF-8、也不是合法 GB18030 的文件（cp1252 / Shift-JIS /
/// Big5 等）。GB18030 解码器对这些字节会产出替换字符 U+FFFD，而替换字符**无法还原成原字节**：
/// 按 gb18030 写回会把原文永久固化成一串问号/方块。原实现丢弃了 `had_errors` 标志，
/// 于是"打开老文件 → 一个字符都没改 → Ctrl+S"就会静默损坏文件。故单独标记，
/// 由 `write_file` 拒绝写入（编辑仍可查看、可复制，只是不落盘）。
fn decode_text(bytes: &[u8]) -> (String, &'static str) {
    let (text, enc) = crate::core::textenc::decode(bytes);
    (text, enc.id())
}

/// 检测文件原始换行风格：'lf' | 'crlf' | 'cr'（混合取占比最大的）
fn detect_line_ending(bytes: &[u8]) -> &'static str {
    let crlf = bytes.windows(2).filter(|w| w == b"\r\n").count();
    let lf = bytes.iter().filter(|&&b| b == b'\n').count() - crlf;
    let cr = bytes.iter().filter(|&&b| b == b'\r').count() - crlf;
    if crlf == 0 && lf == 0 && cr == 0 {
        "lf" // 无换行（空文件/单行）
    } else if crlf >= lf && crlf >= cr {
        "crlf"
    } else if lf >= cr {
        "lf"
    } else {
        "cr"
    }
}

/// 读取文件内容
#[tauri::command]
pub async fn read_file(state: State<'_, AppState>, path: String) -> Result<ReadFileResponse, String> {
    // 句柄级校验（SEC-4）：打开后用 GetFinalPathNameByHandleW 复核真实目标，并从同一句柄读取
    let (file, _real) = state.paths.open_verified_file(&state.db, &path)?;
    let meta = file.metadata().map_err(|e| format!("无法读取文件: {}", e))?;
    if meta.len() > MAX_READ_SIZE {
        return Err(format!("文件过大（{:.1} MB），超过 50 MB 查看上限", meta.len() as f64 / (1024.0 * 1024.0)));
    }
    let modified = meta.modified().ok().map(file_modified_millis);
    // 读 + 长度复核 + 二进制嗅探 + 解码 + 换行扫描全部放进 blocking：
    // 审计——旧实现只把 read 包进 spawn_blocking，50MB 文件的 UTF-8 校验/整份拷贝/
    // 3 遍换行扫描全留在 tokio worker 上（worker 数 = CPU 数，会拖慢其它 async 命令）。
    let (is_binary, content, encoding, line_ending) = tokio::task::spawn_blocking(
        move || -> Result<(bool, String, &'static str, &'static str), String> {
            use std::io::Read;
            // 上限 +1 字节：读满上限说明文件在 metadata 与 read 之间变大了 → 拒绝
            let mut bytes = Vec::new();
            file.take(MAX_READ_SIZE + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("无法读取文件: {}", e))?;
            if bytes.len() as u64 > MAX_READ_SIZE {
                return Err(format!(
                    "文件过大（{:.1} MB），超过 50 MB 查看上限",
                    bytes.len() as f64 / (1024.0 * 1024.0)
                ));
            }
            // 二进制嗅探：前 8KB 含 NUL 字节即视为二进制（与 git 同策略）
            if bytes.iter().take(8192).any(|&b| b == 0) {
                return Ok((true, String::new(), "utf8", "lf"));
            }
            // 先 UTF-8 严格解码，失败回退 GB18030（GBK 超集）
            let (content, encoding) = decode_text(&bytes);
            let line_ending = detect_line_ending(&bytes);
            Ok((false, content, encoding, line_ending))
        },
    )
    .await
    .map_err(|e| format!("读取文件任务失败: {}", e))??;

    Ok(ReadFileResponse {
        content,
        is_binary,
        size: meta.len(),
        line_ending: line_ending.into(),
        encoding: encoding.into(),
        modified,
    })
}

/// 写入文件内容（与 read_file 同款安全校验：多根白名单 + 大小上限）。
/// encoding 指定原编码（'gb18030'）时按原编码编码写回——GBK 文件编辑保存后字节不变，
/// git 不会误报变更（前端按 read_file 返回的 encoding 传入）
///
/// expected_modified：调用方传入打开文件时记录的修改时间（毫秒），写入前比对磁盘现值，
/// 不一致则拒绝写入并返回"文件已被外部修改"（前端据此提示重新加载）。
///
/// 返回值：写入后的新修改时间（毫秒）。**必须回传**——否则前端缓存的仍是打开时的
/// 旧 mtime，连续两次保存的第二次会被自己的上次写入判成"外部修改"（假冲突）。
#[tauri::command]
pub async fn write_file(
    state: State<'_, AppState>,
    path: String,
    content: String,
    encoding: Option<String>,
    expected_modified: Option<u64>,
) -> Result<Option<u64>, crate::error::AppError> {
    // 目标不存在时按父目录校验（支持新建文件），校验内部不跨 await 持锁
    state.paths.check_write_path_allowed(&state.db, &path)?;
    // 解码有损（既非合法 UTF-8 也非合法 GB18030）的文件拒绝写回：内容里的替换字符 U+FFFD
    // 无法还原成原字节，任何一次保存都会把原文件永久固化成一串替换字符。见 `decode_text`。
    if encoding.as_deref() == Some("lossy") {
        return Err(
            "该文件既不是合法的 UTF-8 也不是 GB18030 编码，按原编码写回会损坏原始字节，已取消保存".into(),
        );
    }
    if (content.len() as u64) > MAX_WRITE_SIZE {
        return Err(format!("文件过大（{:.1} MB），超过 10 MB 上限", content.len() as f64 / (1024.0 * 1024.0)).into());
    }
    // 句柄级复核（SEC-4）：把"要写哪个对象"从路径字符串换成内核解析出的真实路径。
    // 已存在 → 打开它并按句柄复核；不存在（新建）→ 按句柄复核父目录再用真实父目录拼目标。
    let target: std::path::PathBuf = {
        let exists = std::path::Path::new(&path).exists();
        match state.paths.open_verified_file(&state.db, &path) {
            Ok((_f, real)) => real,
            Err(e) => {
                if exists {
                    return Err(e.into()); // 存在但复核不通过：拒绝，不当作"新建"
                }
                let p = std::path::Path::new(&path);
                let parent = p.parent().ok_or_else(|| "访问被拒绝".to_string())?;
                let name = p.file_name().ok_or_else(|| "访问被拒绝".to_string())?;
                let (_d, real_parent) = state.paths.open_verified_dir(&state.db, &parent.to_string_lossy())?;
                real_parent.join(name)
            }
        }
    };
    // 审计（S-09）：父目录句柄必须在**写临时文件之前**拿到并一直持有到 rename 完成。
    // 旧实现在 tokio::fs::write(tmp) 之后才校验父目录：窗口内目录被换成指向白名单外的
    // 联接点时，临时文件会先落到外部目录，随后校验失败直接 return，连清理都做不到。
    let parent = target.parent().map(|p| p.to_path_buf());
    let _parent_guard = match &parent {
        Some(parent) => {
            let (guard, real) = state
                .paths
                .open_verified_dir(&state.db, &parent.to_string_lossy())?;
            if real.as_path() != parent.as_path() {
                return Err("目标目录在保存期间发生变化，已取消写入".into());
            }
            Some(guard)
        }
        None => None,
    };
    if let Some(expected) = expected_modified {
        match tokio::fs::metadata(&target).await {
            Ok(m) => match m.modified() {
                Ok(actual) if file_modified_millis(actual) != expected => {
                    return Err(crate::error::AppError::new("file_conflict", "文件已被外部修改，请重新加载后再保存（已取消本次写入）"));
                }
                // modified() 失败：拿不到可比对的时间戳，保守拒绝而不是放行
                Err(e) => return Err(format!("无法读取文件修改时间，已取消写入: {}", e).into()),
                _ => {}
            },
            // 目标不存在（新建）：无冲突可言。其余 IO 错误保守拒绝——
            // 原实现把 stat 失败与"文件不存在"都压成 None 并照写，会在文件被锁定/
            // 权限不足时静默跳过冲突检测。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("无法检查文件状态，已取消写入: {}", e).into()),
        }
    }
    let data: Vec<u8> = match encoding.as_deref() {
        Some("gb18030") => encoding_rs::GB18030.encode(&content).0.into_owned(),
        _ => content.into_bytes(),
    };
    // 原子写：先写同目录临时文件再 rename。直接覆写会在写入中途崩溃/磁盘满时
    // 留下截断的坏文件（大文件整份丢失）。Windows 上 std/tokio 的 rename 会覆盖已存在的目标
    // （MOVEFILE_REPLACE_EXISTING），因此失败分支只清理临时文件——
    // 早期实现先 remove_file(目标) 再 rename，二次失败会直接删掉用户原文件。
    //
    // 临时名带随机后缀：原实现用固定的 `<name>.tmp`，两个并发保存（例如双击 Ctrl+S）
    // 会在同一个临时文件上互相覆盖，必有一次 rename 输掉；预置同名符号链接还会被跟随。
    // 反编译路径早已用 UUID 解决同类问题（core/decompiler.rs），这里对齐。
    let p = target.as_path();
    let tmp = p.with_file_name(format!(
        ".{}.{}.tmp",
        p.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        uuid::Uuid::new_v4()
    ));
    tokio::fs::write(&tmp, &data).await.map_err(|e| format!("无法写入文件: {}", e))?;
    if let Err(e) = tokio::fs::rename(&tmp, p).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("无法写入文件: {}", e).into());
    }
    // 回读新 mtime 供前端更新其冲突检测基线（读失败不视为写入失败）
    Ok(tokio::fs::metadata(p).await.ok().and_then(|m| m.modified().ok()).map(file_modified_millis))
}

/// 文件修改时间 → 距离 UNIX 纪元的毫秒数（用于保存前的外部修改冲突检测）
fn file_modified_millis(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 受限读取：**句柄级复核 + 预检 + 读入后按实际长度复核**（消除 TOCTOU，统一错误文案）。
/// 供图片预览 / 字节码视图 / 反编译 / jar 读取共用，避免四处重复同一段校验。
///
/// 只接受 `AppState`（而不是"调用方先 check_path_allowed 再传路径"）：那样校验与读取
/// 之间仍有窗口（SEC-4），这里把校验与打开合并成一次句柄操作（见 `open_verified_file`）。
/// jar 字节的**小缓存**（PERF-26）：同一份 jar 会被反复读——在文件树里依次点开 5 个条目
/// 就是 5 次整包读（Spring Boot fat jar 20–60MB，每次都要读盘 + 建 ZIP 索引）。
///
/// 键含 `(真实路径, 长度, mtime)`：**路径来自句柄复核**（每次仍照常校验，SEC-4 不放水），
/// 只有"读+解析"这一步被省掉；文件一变（构建产物重写）戳记就不匹配，自然回落到重新读。
///
/// 上限：缓存 ≤64MB 且只留 1 份。常见的 Spring Boot fat jar 在 40–60MB，32MB 会让它们
/// **每次点条目都重新整包读 + 建 ZIP 索引**；64MB 覆盖绝大多数，仍只有一份常驻内存。
/// 缓存项：(句柄复核得到的真实路径, 长度, mtime 毫秒, 字节)。
/// 起别名是为了压住 `clippy::type_complexity`——顺带让上面那句"键是什么"一眼可读
type JarCacheEntry = (String, u64, i64, std::sync::Arc<Vec<u8>>);
static JAR_CACHE: std::sync::Mutex<Option<JarCacheEntry>> = std::sync::Mutex::new(None);
const JAR_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

async fn read_file_cached(
    state: &AppState,
    path: &str,
    what: &str,
) -> Result<std::sync::Arc<Vec<u8>>, String> {
    let (file, real) = state.paths.open_verified_file(&state.db, path)?;
    let meta = file.metadata().map_err(|e| format!("无法读取文件: {}", e))?;
    let key = real.to_string_lossy().to_string();
    let stamp = (meta.len(), mtime_millis(&meta));
    if let Ok(g) = JAR_CACHE.lock() {
        if let Some((k, len, mtime, bytes)) = g.as_ref() {
            if *k == key && *len == stamp.0 && *mtime == stamp.1 {
                return Ok(std::sync::Arc::clone(bytes));
            }
        }
    }
    let bytes = read_file_limited(state, path, crate::core::jarfile::MAX_JAR_SIZE, what).await?;
    let arc = std::sync::Arc::new(bytes);
    if stamp.0 <= JAR_CACHE_MAX_BYTES {
        if let Ok(mut g) = JAR_CACHE.lock() {
            *g = Some((key, stamp.0, stamp.1, std::sync::Arc::clone(&arc)));
        }
    }
    Ok(arc)
}

/// 文件 mtime 的毫秒表示（拿不到就用 0：那会让戳记与缓存的键永远不匹配，退化成每次重读）
fn mtime_millis(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

async fn read_file_limited(
    state: &AppState,
    path: &str,
    max: u64,
    what: &str,
) -> Result<Vec<u8>, String> {
    let over = |len: u64| {
        format!(
            "{}过大（{:.1} MB），超过 {} MB 上限",
            what,
            len as f64 / (1024.0 * 1024.0),
            max / (1024 * 1024)
        )
    };
    let (file, _real) = state.paths.open_verified_file(&state.db, path)?;
    let meta = file.metadata().map_err(|e| format!("无法读取文件: {}", e))?;
    if meta.len() > max {
        return Err(over(meta.len()));
    }
    let bytes = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        // 多读 1 字节：读满上限说明文件在 metadata 与 read 之间变大，交由下面复核拒绝
        let mut buf = Vec::new();
        file.take(max + 1).read_to_end(&mut buf).map(|_| buf)
    })
    .await
    .map_err(|e| format!("读取文件任务失败: {}", e))?
    .map_err(|e| format!("无法读取文件: {}", e))?;
    if bytes.len() as u64 > max {
        return Err(over(bytes.len() as u64));
    }
    Ok(bytes)
}

/// 图片预览大小上限（base64 放大 1/3，避免 IPC 传输爆内存）。
/// 20MB 图片编码后约 26.7MB，再经 Tauri 序列化/JS 字符串复制，峰值可能到原文件数倍；
/// 8MB 覆盖正常截图/图标，超出时明确报错而不是让进程冒 OOM 风险。
const MAX_IMAGE_SIZE: u64 = 8 * 1024 * 1024;

/// 读取图片为 base64（内建预览，前端拼 data URL）
#[tauri::command]
pub async fn read_image_data(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let bytes = read_file_limited(&state, &path, MAX_IMAGE_SIZE, "图片").await?;
    // base64 编码是纯 CPU（8MB → ~10.7MB 字符串），与 read_file_base64 同口径放 blocking，
    // 不占 tokio worker（审计：旧实现直接在 async worker 上 encode）
    tokio::task::spawn_blocking(move || {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        STANDARD.encode(&bytes)
    })
    .await
    .map_err(|e| format!("图片编码任务失败: {}", e))
}

/// 文档内嵌预览的大小上限（PDF / DOCX）。
///
/// base64 会再膨胀 1/3，50MB 文件编码后约 67MB，再经 Tauri IPC 序列化与 JS 字符串复制，
/// 峰值已是原文件的数倍；再大就该改用流式协议，而不是继续加压。
const MAX_DOCUMENT_SIZE: u64 = 50 * 1024 * 1024;
/// DOCX 的 ZIP 条目数与解压后总字节上限（防压缩炸弹）。
/// 浏览器端 docx-preview 会把条目解压进内存，后端先看中央目录的声明值——
/// 拦不住"声明很小、实际很大"的恶意包，但能挡住绝大多数畸形/超大文档。
const MAX_DOCX_ENTRIES: usize = 20_000;
const MAX_DOCX_UNCOMPRESSED: u64 = 256 * 1024 * 1024;

/// 校验 DOCX 的 ZIP 结构（条目数、声明解压体积、加密标记、必要条目）。
fn validate_docx_zip(bytes: &[u8]) -> Result<(), String> {
    use std::io::Cursor;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("不是有效的 DOCX 文件（无法解析 ZIP 结构：{}）", e))?;
    if archive.len() > MAX_DOCX_ENTRIES {
        return Err(format!(
            "DOCX 内条目过多（{} 个），超过 {} 个预览上限",
            archive.len(),
            MAX_DOCX_ENTRIES
        ));
    }
    let mut total: u64 = 0;
    let mut has_document = false;
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| format!("DOCX 条目读取失败: {}", e))?;
        if entry.encrypted() {
            return Err("DOCX 已加密，无法内嵌预览；请用 Word/WPS 打开".into());
        }
        total = total.saturating_add(entry.size());
        if total > MAX_DOCX_UNCOMPRESSED {
            return Err(format!(
                "DOCX 解压后体积超过 {} MB，已拒绝内嵌预览",
                MAX_DOCX_UNCOMPRESSED / (1024 * 1024)
            ));
        }
        if entry.name().map(|n| n == "word/document.xml").unwrap_or(false) {
            has_document = true;
        }
    }
    if !has_document {
        return Err("不是有效的 DOCX 文件（缺少 word/document.xml）".into());
    }
    Ok(())
}

/// 读取 PDF / DOCX 字节为 base64（前端交给 pdf.js / docx-preview 渲染）。
///
/// 与图片预览同一条受限读取链路：白名单 + 句柄级真实路径复核 + 读入后按实际长度复核。
/// 编码与 ZIP 校验都是 CPU 工作（50MB 的 base64 约 67MB），放 `spawn_blocking`，
/// 不占 tokio worker。
#[tauri::command]
pub async fn read_file_base64(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let bytes = read_file_limited(&state, &path, MAX_DOCUMENT_SIZE, "文档").await?;
    let is_docx = Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("docx"))
        .unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        if is_docx {
            validate_docx_zip(&bytes)?;
        }
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        Ok::<_, String>(STANDARD.encode(&bytes))
    })
    .await
    .map_err(|e| format!("读取文档任务失败: {}", e))?
}

/// hex 视图分页读取响应：一页 rows 行 × 16 字节
/// 字段名保持 snake_case：响应 DTO 与 Rust 字段同名（命名规则见 `crate::contract`），
/// 前端 `HexPage` 类型按同名读取；只有请求参数结构体才用 camelCase
#[derive(Debug, Serialize)]
pub struct HexPage {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub total_size: u64,
}

/// 分页读取二进制内容（hex 视图按需加载，大文件不整体进内存/IPC）
#[tauri::command]
pub async fn read_hex_page(app: tauri::AppHandle, path: String, offset: u64, rows: u32) -> Result<HexPage, String> {
    // 审计：整段（DB 查询 + canonicalize + 打开句柄 + seek/read）原先直接跑在 async worker 上。
    // 与 read_file_base64 同口径整段搬进 spawn_blocking。
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 句柄级校验（SEC-4）：打开并复核真实目标后从同一句柄定位读取
        let (mut file, _real) = state.paths.open_verified_file(&state.db, &path)?;
        let rows = rows.clamp(1, 1024);
        let total_size = file.metadata().map_err(|e| format!("无法读取文件: {}", e))?.len();
        use std::io::{Read, Seek, SeekFrom};
        file.seek(SeekFrom::Start(offset)).map_err(|e| format!("无法读取文件: {}", e))?;
        let mut bytes = vec![0u8; rows as usize * 16];
        let n = file.read(&mut bytes).map_err(|e| format!("无法读取文件: {}", e))?;
        bytes.truncate(n);
        Ok(HexPage { offset, bytes, total_size })
    })
    .await
    .map_err(|e| format!("读取 hex 分页任务失败: {}", e))?
}

/// 读取 .class 文件为字节码视图文本（javap 风格，只读）
#[tauri::command]
pub async fn read_class_file(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let bytes = read_file_limited(&state, &path, MAX_READ_SIZE, "文件").await?;
    // 1812 行的字节码解析器是纯 CPU 工作（大 class 上几十 ms），不该占 tokio worker
    // ——worker 数 = CPU 数，占用期间其它 async 命令只能排队（PERF-30）
    tokio::task::spawn_blocking(move || crate::core::classfile::disassemble_class(&bytes))
        .await
        .map_err(|e| format!("解析 class 文件任务失败: {}", e))?
}

/// 反编译 .class 文件为 Java 源码（捆绑 CFR，失败由前端回退字节码视图）
#[tauri::command]
pub async fn decompile_class(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let bytes = read_file_limited(&state, &path, MAX_READ_SIZE, "文件").await?;
    crate::core::decompiler::decompile_class_bytes(&bytes).await
}

/// 列 jar 条目（nested 为嵌套 jar 条目链，支持 Spring Boot fat jar）
#[tauri::command]
pub async fn list_jar(
    state: State<'_, AppState>,
    path: String,
    nested: Vec<String>,
) -> Result<Vec<crate::core::jarfile::JarEntryInfo>, String> {
    let bytes = read_file_cached(&state, &path, "jar").await?;
    // 解析 ZIP 中央目录是纯 CPU 工作（fat jar 上是几十 MB 的活），放 spawn_blocking：
    // 与 search_files 等已改造的命令同口径，不占用 tokio worker 线程跑同步解析。
    // `innermost_archive`（逐层解压嵌套 jar，单层上限 50MB×4 层）**也必须进来**——它原先
    // 留在 await 之后、spawn_blocking 之前，正是这段注释说"放 spawn_blocking"却没放进去的
    // 那一半（PERF-30）
    tokio::task::spawn_blocking(move || {
        let inner = crate::core::jarfile::innermost_archive(&bytes, &nested)?;
        crate::core::jarfile::list_entries(inner.as_ref())
    })
    .await
    .map_err(|e| format!("列 jar 条目任务失败: {}", e))?
}

/// jar 条目读取响应：kind = text（已解码）/ class（已反编译）/ binary（base64）
#[derive(Debug, Serialize)]
pub struct JarEntryContent {
    pub content: String,
    pub kind: String,
    pub size: u64,
}

/// 读取 jar 条目内容
#[tauri::command]
pub async fn read_jar_entry(
    state: State<'_, AppState>,
    path: String,
    nested: Vec<String>,
    name: String,
) -> Result<JarEntryContent, String> {
    let bytes = read_file_cached(&state, &path, "jar").await?;
    // 先判类型：`name` 下面要 move 进闭包，报错文案留一份副本
    let is_class = name.to_ascii_lowercase().ends_with(".class");
    let name_for_err = name.clone();
    // 解压指定条目是同步 CPU 工作（fat jar 上可达数十 ms），放进 spawn_blocking 不占 tokio worker。
    // 与 list_jar 同一口径——那里已改，这里原先漏了。
    let (entry, size) = tokio::task::spawn_blocking(move || {
        let entry = crate::core::jarfile::read_entry(&bytes, &nested, &name)?;
        let size = entry.len() as u64;
        Ok::<_, String>((entry, size))
    })
    .await
    .map_err(|e| format!("读取 jar 条目任务失败: {}", e))??;

    // jar 条目内嵌返回上限：text/binary/class 全部走 IPC，必须在这里封顶。
    // 大条目（尤其二进制 base64）会让峰值内存到原文件数倍；超限明确报错，不静默截断。
    const MAX_INLINE_JAR_ENTRY: u64 = 8 * 1024 * 1024;
    if size > MAX_INLINE_JAR_ENTRY {
        return Err(format!(
            "jar 条目「{}」过大（{:.1} MB），超过 {} MB 内嵌预览上限",
            name_for_err,
            size as f64 / (1024.0 * 1024.0),
            MAX_INLINE_JAR_ENTRY / (1024 * 1024)
        ));
    }

    if is_class {
        // class：CFR 反编译，失败回退字节码视图（与 readClassFile 前端回退同策略）。
        // 反编译要起 java 子进程，本身是 async，故不并入上面的 spawn_blocking
        let content = match crate::core::decompiler::decompile_class_bytes(&entry).await {
            Ok(src) => src,
            Err(e) => {
                log::warn!("[nexus] jar 内 class 反编译失败，回退字节码视图: {}", e);
                // 回退路径同样是那 1812 行解析器：一并挪出 tokio worker（PERF-30）。
                // 克隆一份字节给阻塞任务——下面的"两种视图都失败 → 二进制"还要用原始 entry
                let bytes_for_disasm = entry.clone();
                let disassembled = tokio::task::spawn_blocking(move || {
                    crate::core::classfile::disassemble_class(&bytes_for_disasm)
                })
                .await
                .map_err(|e| format!("解析 class 字节码任务失败: {}", e))?;
                match disassembled {
                    Ok(src) => src,
                    Err(e2) => {
                        // 反编译与字节码视图都失败（损坏 / 截断 / 非 class 内容）：
                        // 按二进制返回，前端用 hex 视图内存模式渲染——直接报错会让用户
                        // 连原始字节都看不到
                        log::warn!("[nexus] jar 内 class 字节码视图也失败，回退十六进制: {}", e2);
                        use base64::{engine::general_purpose::STANDARD, Engine as _};
                        return Ok(JarEntryContent {
                            content: STANDARD.encode(&entry),
                            kind: "binary".into(),
                            size,
                        });
                    }
                }
            }
        };
        Ok(JarEntryContent { content, kind: "class".into(), size })
    } else {
        // 二进制探测 + base64/文本解码同属同步 CPU（大条目的 base64 是 MB 级编码），一并挪出
        let (content, kind) = tokio::task::spawn_blocking(move || {
            if entry.iter().take(8192).any(|&b| b == 0) {
                // 二进制：base64（前端 hex 视图内存模式渲染）
                use base64::{engine::general_purpose::STANDARD, Engine as _};
                (STANDARD.encode(&entry), "binary")
            } else {
                (decode_text(&entry).0, "text")
            }
        })
        .await
        .map_err(|e| format!("解码 jar 条目任务失败: {}", e))?;
        Ok(JarEntryContent { content, kind: kind.into(), size })
    }
}

/// 目录条目数上限：超大目录一次性进内存/IPC 会拖垮渲染，超限直接报错而非静默截断
const MAX_DIR_ENTRIES: usize = 20_000;

/// 列出目录内容（受多根白名单约束：项目根 + 各服务/模板工作目录）
///
/// 历史：本命令曾以"FilePicker 需要浏览整个文件系统"为由不限制读取范围，但目录选择现已改用
/// 系统原生对话框（`@tauri-apps/plugin-dialog`），该豁免失去依据，于是任意路径的目录结构与
/// 文件名可被枚举（而 `read_file` 有白名单）——同类危险操作两套口径。现已统一走白名单。
#[tauri::command]
pub async fn list_directory(state: State<'_, AppState>, path: String) -> Result<Vec<FileEntry>, String> {
    // 句柄级校验（SEC-4）：打开目录句柄复核真实目标，随后按**核实后的路径**列目录
    let (_dir_handle, real) = state.paths.open_verified_dir(&state.db, &path)?;
    // 条目 path 仍以用户给的原始路径为前缀（前端按它做展开/拼接，换成 verbatim 形式会显示成 \\?\C:\…），
    // 读取侧用的是核实后的 real
    let display_prefix = path.trim_end_matches(['/', '\\']).to_string();

    // 整个列目录过程放进**一次** `spawn_blocking`（PERF-15）：原先走 `tokio::fs`，
    // 每个条目要两次线程池往返（`next_entry` 与 `metadata` 各自 `asyncify` 一次），
    // `MAX_DIR_ENTRIES=20000` 时最坏 4 万次往返；而 Windows 上 std 的
    // `DirEntry::metadata` **本身不发 syscall**（find 的数据已缓存），逐项 await
    // 反而把廉价操作变贵。与 `commands/search.rs` 的 `search_in_dir` 同一写法。
    let entries = tokio::task::spawn_blocking(move || -> Result<Vec<FileEntry>, String> {
        let read_dir = std::fs::read_dir(&real).map_err(|e| format!("读取目录失败: {}", e))?;
        let mut entries = vec![];
        for entry in read_dir {
            if entries.len() >= MAX_DIR_ENTRIES {
                return Err(format!("目录条目过多（超过 {} 条），请改用更具体的目录", MAX_DIR_ENTRIES));
            }
            let entry = entry.map_err(|e| format!("读取条目失败: {}", e))?;
            let metadata = entry.metadata().map_err(|e| format!("读取元数据失败: {}", e))?;
            let name = entry.file_name().to_string_lossy().to_string();

            entries.push(FileEntry {
                name: name.clone(),
                // 用原始前缀拼（而不是 entry.path()，那是 verbatim 形式）
                path: format!("{}/{}", display_prefix, name),
                is_dir: metadata.is_dir(),
                size: metadata.len(),
                extension: std::path::Path::new(&name)
                    .extension()
                    .map(|e| e.to_string_lossy().to_string()),
            });
        }
        Ok(entries)
    })
    .await
    .map_err(|e| format!("列目录任务失败: {}", e))??;

    // 目录在前，文件在后，按名称排序。
    // 排序键**预计算**一次：`sort_by` 的比较器会被调用 O(n log n) 次，在比较器里
    // `to_lowercase()` 会分配约 2 倍比较次数的临时字符串（n=20000 时近 30 万次分配）。
    // 同仓库 core/jarfile.rs 已用同一写法。
    let mut keyed: Vec<(bool, String, FileEntry)> = entries
        .into_iter()
        .map(|e| (!e.is_dir, e.name.to_lowercase(), e))
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    Ok(keyed.into_iter().map(|(_, _, e)| e).collect())
}

// ─── Tests ──────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    /// 编码判定三态：合法 UTF-8 / 合法 GB18030 / 两者都不是（lossy）。
    ///
    /// lossy 的后果是"打开老文件 → 什么都没改 → Ctrl+S"就把原字节固化成一串替换字符，
    /// 故必须与普通 gb18030 区分开（`write_file` 见到 lossy 直接拒绝写）。
    #[test]
    fn test_decode_text_marks_lossy_when_neither_utf8_nor_gb18030() {
        // 合法 UTF-8 中文
        let (text, enc) = decode_text("中文 abc".as_bytes());
        assert_eq!(enc, "utf8");
        assert_eq!(text, "中文 abc");

        // 合法 GBK：'中' = D6 D0，'文' = CE C4。
        // 这串字节不是合法 UTF-8（0xD6 是两字节前导，但后继 0xD0 超出 0x80–0xBF），
        // 所以下面的 `enc == "gb18030"` 同时就在检查这个前提——若它其实合法，
        // decode_text 会判成 utf8 而断言失败。
        let gbk = [0xD6u8, 0xD0, 0xCE, 0xC4];
        let (text, enc) = decode_text(&gbk);
        assert_eq!(enc, "gb18030");
        assert_eq!(text, "中文");

        // 0xE9 单独出现（Latin-1 的 'é'）：GB18030 里是非法的两字节前导 → 解出替换字符
        let latin1 = [b'c', b'a', b'f', 0xE9];
        let (text, enc) = decode_text(&latin1);
        assert_eq!(enc, "lossy", "既非 UTF-8 也非 GB18030 的字节必须标为 lossy");
        assert!(text.contains('\u{FFFD}'), "lossy 文本里应能观察到替换字符: {:?}", text);
    }
    #[test]
    fn test_detect_line_ending() {
        assert_eq!(detect_line_ending(b""), "lf"); // 空文件/单行默认 lf
        assert_eq!(detect_line_ending(b"a\nb\n"), "lf");
        assert_eq!(detect_line_ending(b"a\r\nb\r\n"), "crlf");
        assert_eq!(detect_line_ending(b"a\rb\r"), "cr");
        // 混合：取占比最大者
        assert_eq!(detect_line_ending(b"a\r\nb\r\nc\n"), "crlf");
    }

    /// Windows：`/select,` 的引号**只包路径**，开关必须在引号外。
    ///
    /// 这条钉的是一个用户报过的症状：文件名里有空格时（`第01章 计算机系统概述.md`），
    /// `Command::arg` 会把整串（含 `/select,`）一起加引号，explorer 认不出来，
    /// 于是打开默认位置「文档」——而路径没空格的文件看着完全正常。
    /// 三条断言分别对应：含空格路径、不含空格路径（同一规则，少一个分支就少一种失败形态）、
    /// 以及开关的位置本身。
    #[cfg(target_os = "windows")]
    #[test]
    fn test_explorer_select_arg_quotes_only_the_path() {
        assert_eq!(
            explorer_select_arg(r"C:\Users\me\Desktop\学习\第01章 计算机系统概述.md").unwrap(),
            "/select,\"C:\\Users\\me\\Desktop\\学习\\第01章 计算机系统概述.md\""
        );
        assert_eq!(
            explorer_select_arg(r"C:\proj\a.md").unwrap(),
            "/select,\"C:\\proj\\a.md\"",
            "不含空格的路径也照样加引号：一种规则比两种少一类失败形态"
        );
        let arg = explorer_select_arg(r"C:\a b\c.md").unwrap();
        assert!(
            arg.starts_with("/select,\""),
            "引号必须从 /select, **之后**开始（原来就是把开关也包进去了）：{}",
            arg
        );
        // 无法表达的路径 → None，调用方降级为打开所在目录
        assert!(explorer_select_arg("C:\\a\"b\\c.md").is_none());
    }

    /// `GetFinalPathNameByHandleW` 的结果带 `\\?\` 前缀，而 ShellExecute 要普通 Win32 路径。
    /// 只剥盘符与 UNC 两种；卷 GUID 路径剥掉就不合法了，必须原样保留。
    #[cfg(target_os = "windows")]
    #[test]
    fn test_shell_visible_path_strips_only_verbatim_file_paths() {
        assert_eq!(shell_visible_path(Path::new(r"\\?\C:\work\a.doc")), r"C:\work\a.doc");
        assert_eq!(
            shell_visible_path(Path::new(r"\\?\UNC\server\share\a.doc")),
            r"\\server\share\a.doc"
        );
        assert_eq!(shell_visible_path(Path::new(r"C:\work\a.doc")), r"C:\work\a.doc");
        // 卷 GUID 形式：`\\?\Volume{...}\a.doc` 剥掉前缀后 `Volume{...}` 不是合法路径
        let volume = r"\\?\Volume{00000000-0000-0000-0000-000000000000}\a.doc";
        assert_eq!(shell_visible_path(Path::new(volume)), volume);
    }

    /// DOCX 预检：非 ZIP / 缺 `word/document.xml` 必须给出明确错误，而不是交给前端空转。
    #[test]
    fn test_validate_docx_zip_rejects_non_zip() {
        let err = validate_docx_zip(b"not a zip").expect_err("非 ZIP 应被拒绝");
        assert!(err.contains("不是有效的 DOCX"), "错误应说清原因，实际: {}", err);
    }

    #[test]
    fn test_validate_docx_zip_requires_document_xml() {
        use std::io::{Cursor, Write};
        let mut out = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut out);
            writer
                .start_file("[Content_Types].xml", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"<Types/>").unwrap();
            writer.finish().unwrap();
        }
        let err = validate_docx_zip(out.get_ref()).expect_err("缺少 word/document.xml 应被拒绝");
        assert!(err.contains("word/document.xml"), "错误应指出缺哪一项，实际: {}", err);
    }

    #[test]
    fn test_validate_docx_zip_accepts_minimal_package() {
        use std::io::{Cursor, Write};
        let mut out = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut out);
            for (name, body) in [
                ("[Content_Types].xml", &b"<Types/>"[..]),
                ("word/document.xml", &b"<document/>"[..]),
            ] {
                writer
                    .start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(body).unwrap();
            }
            writer.finish().unwrap();
        }
        validate_docx_zip(out.get_ref()).expect("最小 DOCX 包应通过预检");
    }
}
