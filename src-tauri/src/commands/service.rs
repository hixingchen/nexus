use tauri::{Manager, State};
use serde::{Deserialize, Serialize};
use rusqlite::OptionalExtension;
use crate::AppState;
use crate::commands::paths::PathAllowlist;
use crate::models::{Service, ServiceTemplate};
use crate::database::{query_services_by_project, Database};
use crate::commands::process::DeleteResult;

/// 默认文件监听排除规则
const DEFAULT_WATCH_EXCLUDE: &str = "node_modules\n.git\ndist\ntarget\n__pycache__\n.next\nbuild\ncoverage\n*.log";

// ─── 服务配置校验（命令体与测试共用）─────────────────────────────
//
// 为什么抽成独立函数（ARCH-26）：这三类校验才是"会出事"的地方——cwd 与监听路径会进入
// 文件访问白名单的**根集合**（见 commands/paths.rs 的"配置路径收口"），工具命令是前端
// 直接提交的 JSON 文本。而它们此前只写在命令体里，命令签名带 `State<AppState>`（测试
// 构造不出来），于是那 11 条测试测的全是"合法输入、SQL 写对了没有"。
// 收成只依赖 `Database` / `PathAllowlist` / `&str` 之后，校验本身可以直接被测。
//
// **只搬位置，不改语义**：五个服务/模板写入口（add / update / 从模板添加 / 模板新建 /
// 模板编辑）此前各自抄一遍，现在统一走下面两个函数。

/// 工具命令配置（前端提交的 JSON 文本）是否合法。空串 = 未配置（调用方归一为 `[]`）。
///
/// 不在保存入口拦下的话，非法 JSON 只会在运行时解析失败：工具面板空转、报错点离现场很远
/// 打开端口：0 = 自动；其余必须是合法 TCP 端口。
pub(crate) fn validate_open_port(port: i32) -> Result<(), String> {
    if !(0..=65535).contains(&port) {
        return Err("打开端口必须在 0-65535 之间（0 = 自动）".into());
    }
    Ok(())
}

/// 同一项目内不允许两个服务声明同一个「打开端口」。
///
/// `open_enabled=false` 或 `open_port=0`（自动）不参与——它们没有固定端口声明。
/// 更新时用 `exclude_id` 排除自己；从模板添加/新建服务时传 None。
///
/// 为什么在保存入口拦：两个服务抢同一个端口，运行时必然有一个起不来，而失败现场
/// （日志里的 EADDRINUSE）离配置现场很远；保存时直接说清是哪个服务用掉了它。
fn ensure_open_port_unique_in_project(
    conn: &rusqlite::Connection,
    project_id: &str,
    open_enabled: bool,
    open_port: i32,
    exclude_id: Option<&str>,
) -> Result<(), String> {
    if !open_enabled || open_port <= 0 {
        return Ok(());
    }
    let other: Option<String> = conn.query_row(
        "SELECT name FROM services \
         WHERE project_id=?1 AND open_enabled=1 AND open_port=?2 AND id<>?3 \
         ORDER BY sort_index LIMIT 1",
        rusqlite::params![project_id, open_port, exclude_id.unwrap_or("")],
        |r| r.get(0),
    ).optional().map_err(|e| format!("检查端口冲突失败: {}", e))?;
    match other {
        Some(name) => Err(format!(
            "打开端口 {} 已被本项目服务「{}」使用，请换一个端口",
            open_port, name
        )),
        None => Ok(()),
    }
}

pub(crate) fn validate_tool_commands(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Ok(());
    }
    serde_json::from_str::<Vec<crate::models::ToolCommand>>(raw)
        .map(|_| ())
        .map_err(|e| format!("工具命令配置不是合法 JSON: {}", e))
}

/// 构建超时：0 = 不限制，正数 = 秒数。负数没有语义，保存时直接拒绝。
pub(crate) fn validate_build_timeout(secs: i64) -> Result<(), String> {
    if secs < 0 {
        return Err("构建超时不能为负数（0 = 不限制）".into());
    }
    Ok(())
}

/// 目录收口：工作目录 + 监听路径（两者都是"即将进入白名单的根"）。
///
/// `watch_paths` 为空 / `[]` 表示"跟随工作目录"（值由上面已校验过的 cwd 派生），跳过；
/// 其余情况逐项按 `ensure_config_dir_allowed` 校验（驱动器根/系统目录一律拒绝，
/// 项目外目录必须经「选择目录」显式确认过）。
pub(crate) fn validate_config_dirs(
    db: &Database,
    paths: &PathAllowlist,
    cwd: &str,
    watch_paths: &str,
) -> Result<(), String> {
    // 工作目录允许在项目外（AI 添加服务时没有「选择目录」按钮）：服务可以不在
    // 项目目录里，但路径必须准确——真实存在的目录、非驱动器根/系统/用户敏感目录。
    // 监听路径的显式值仍按完整收口（默认跟随 cwd 时不校验）。
    paths.ensure_service_dir_allowed(cwd, "工作目录")?;
    let follows_cwd = watch_paths.trim().is_empty() || watch_paths.trim() == "[]";
    if !follows_cwd {
        paths.ensure_watch_paths_allowed(db, watch_paths)?;
    }
    Ok(())
}

/// 服务更新参数
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateServiceParams {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub enabled: bool,
    pub show_file_tree: bool,
    /// 是否显示卡片上的「打开」按钮；旧前端不传 = 关闭
    #[serde(default)]
    pub open_enabled: bool,
    /// 指定打开端口；0/不传 = 自动（唯一监听端口时直接用它）
    #[serde(default)]
    pub open_port: i32,
    pub tool_commands: String,
    /// 重启前构建命令；**不传 = 保持原值**（旧前端/通用 MCP 的全量更新不应把已配置的
    /// 构建命令静默清空），空串 = 不构建
    #[serde(default)]
    pub build_command: Option<String>,
    /// 构建超时（秒）：0 = 不限制；**不传 = 保持原值**
    #[serde(default)]
    pub build_timeout_secs: Option<i64>,
    /// 开机启动（见 core::boot）：保存前会校验 boot_check 并同步 manifest。
    /// 默认值让旧前端/旧测试的载荷仍能反序列化（不传 = 不开机启动）。
    #[serde(default)]
    pub boot_enabled: bool,
    #[serde(default)]
    pub boot_order: i32,
    #[serde(default)]
    pub boot_check: String,
    #[serde(default)]
    pub boot_required: bool,
    /// s4u / password；空串/旧客户端按 s4u
    #[serde(default)]
    pub boot_credential_mode: String,
    /// 本地服务的就绪检查 JSON；**不传 = 保持原值**（通用 MCP 桥的全量更新可能不带
    /// 这个新字段，缺省成空串会把用户配置静默清掉），空串 = 进程存活即就绪
    #[serde(default)]
    pub health_check: Option<String>,
    /// 未就绪时是否阻断「全部启动」的后续服务；**不传 = 保持原值**
    #[serde(default)]
    pub health_required: Option<bool>,
    /// 崩溃后自动重启；**不传 = 保持原值**（同 health_check：旧前端/MCP 全量更新
    /// 不应把用户的关闭状态重置回开启）
    #[serde(default)]
    pub crash_restart: Option<bool>,
}

/// 服务添加参数
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddServiceParams {
    pub project_id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub tool_commands: String,
    /// 重启前构建命令；不传 = 不构建（空串）
    #[serde(default)]
    pub build_command: Option<String>,
    /// 构建超时（秒）：不传 = 600；0 = 不限制
    #[serde(default)]
    pub build_timeout_secs: Option<i64>,
    /// 以下四项不传时用默认值（`None`）。
    ///
    /// 为什么要放开：此前"添加服务"只能填名称/命令/工作目录，其余四项在
    /// `insert_service` 里写死，用户想配监听规则或目录树开关得先把服务建出来、
    /// 再点开卡片开另一个面板。改成服务面板新建后，一次填写就能配全，所以这里
    /// 得能接收它们；不传的老调用点行为完全不变。
    #[serde(default)]
    pub watch_include: Option<String>,
    #[serde(default)]
    pub watch_exclude: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub show_file_tree: Option<bool>,
    #[serde(default)]
    pub open_enabled: Option<bool>,
    #[serde(default)]
    pub open_port: Option<i32>,
    /// 开机启动四项不传时用默认值（关闭 / 顺序 0 / 无就绪检查 / 非必需）
    #[serde(default)]
    pub boot_enabled: Option<bool>,
    #[serde(default)]
    pub boot_order: Option<i32>,
    #[serde(default)]
    pub boot_check: Option<String>,
    #[serde(default)]
    pub boot_required: Option<bool>,
    #[serde(default)]
    pub boot_credential_mode: Option<String>,
    /// 本地服务的就绪检查 JSON；不传 = 进程存活即就绪
    #[serde(default)]
    pub health_check: Option<String>,
    /// 未就绪时是否阻断「全部启动」的后续服务；不传 = 阻断（原有行为）
    #[serde(default)]
    pub health_required: Option<bool>,
    /// 崩溃后自动重启；不传 = 默认开启（与本次改动之前的行为一致）
    #[serde(default)]
    pub crash_restart: Option<bool>,
}

/// 获取某个项目下的所有服务
#[tauri::command]
pub fn get_services(state: State<AppState>, project_id: String) -> Result<Vec<Service>, String> {
    if project_id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    state.db.with_conn(|conn| query_services_by_project(conn, &project_id))
}

/// 给项目添加一个服务
///
/// 安全设计：`command` 字段来自用户在项目中配置的服务命令。
/// 信任边界：用户只能管理自己的项目，命令执行在其配置的工作目录中。
/// 命令通过 `cmd /C`（Windows 含 shell 元字符时）或直接执行，见 `process::build_command`。
#[tauri::command]
pub fn add_service(
    state: State<AppState>,
    params: AddServiceParams,
) -> Result<Service, String> {
    if params.project_id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    if params.name.trim().is_empty() { return Err("名称不能为空".into()); }
    if params.command.trim().is_empty() { return Err("命令不能为空".into()); }
    // 工具命令是前端直接提交的 JSON 文本：非法 JSON 只会在运行时解析失败，
    // 在保存入口拦截；空串表示"未配置"，由下方统一归一为 []
    validate_tool_commands(&params.tool_commands)?;
    let cwd = params.cwd.replace('\\', "/");
    // 工作目录/监听路径会进入文件访问白名单（见 commands/paths.rs 的"配置路径收口"）：
    // 必须存在、不是系统/用户敏感目录，且位于项目内或经用户显式选择过
    validate_config_dirs(&state.db, &state.paths, &cwd, &params.watch_paths)?;
    let tool_commands = if params.tool_commands.trim().is_empty() { "[]".to_string() } else { params.tool_commands.clone() };
    let svc = insert_service_row(&state.db, &params, &cwd, &tool_commands)?;
    // 配置已落库；manifest 同步失败只留痕，不回滚用户刚保存的服务
    if let Err(e) = crate::core::boot::sync_all_manifests(&state.db) {
        log::warn!("[nexus] 添加服务后同步开机启动 manifest 失败: {}", e);
    } else {
        crate::commands::boot::reload_all_if_running();
    }
    Ok(svc)
}

/// 工具命令为空（未提供 / 显式空列表）时按**工作目录的真实项目配置**预填常用项
/// （见 `core::tool_suggestions`，读 package.json scripts / pom.xml /
/// build.gradle 等真实文件）。
///
/// AI 直接 `add_service` 与从模板添加都不经过编辑面板，这里是它们拿到常用命令的
/// 确定性入口——只靠工具描述引导 AI 自己填 `toolCommands` 实测经常为空。
/// 落在列表里的条目随时可在面板里改 / 删；更新服务（update_service）不做推断，
/// 尊重用户清空的选择。
fn fill_suggested_tool_commands(cwd: &str, tool_commands: &str) -> String {
    if !tool_commands.trim().is_empty() && tool_commands.trim() != "[]" {
        return tool_commands.to_string();
    }
    let suggested = crate::core::tool_suggestions::suggest_tool_commands_for_dir(
        std::path::Path::new(cwd.trim()),
    );
    if suggested.is_empty() {
        "[]".to_string()
    } else {
        serde_json::to_string(&suggested).unwrap_or_else(|_| "[]".to_string())
    }
}

/// 插入服务行（只有 Database 依赖，便于测试；命令侧先做路径收口校验再调它）
pub(crate) fn insert_service_row(
    db: &Database,
    params: &AddServiceParams,
    cwd: &str,
    tool_commands: &str,
) -> Result<Service, String> {
    // 空 cwd 的服务会顺利落库、直到点启动才报"工作目录为空"（core::process::start 拒绝）：
    // 建的时候就应该挡下来，并说明要填服务实际目录。
    if cwd.trim().is_empty() {
        return Err(
            "工作目录不能为空：请填服务实际所在的目录（启动命令、构建产物所在的目录）".into(),
        );
    }
    let tool_commands = fill_suggested_tool_commands(cwd, tool_commands);
    db.with_conn(|conn| {
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM projects WHERE id=?1", [&params.project_id], |r| r.get(0)
        ).unwrap_or(false);
        if !exists { return Err("所属项目不存在".into()); }

        let id = uuid::Uuid::new_v4().to_string();
        let max_sort: i32 = conn.query_row(
            "SELECT COALESCE(MAX(sort_index), -1) FROM services WHERE project_id=?1",
            [&params.project_id], |r| r.get(0)
        ).unwrap_or(-1);
        let wp = if params.watch_paths.trim().is_empty() || params.watch_paths == "[]" {
            if cwd.is_empty() {
                "[]".to_string()
            } else {
                // 用 serde_json 序列化，避免 cwd 含引号/反斜杠时生成非法 JSON
                serde_json::to_string(&vec![cwd.to_string()]).unwrap_or_else(|_| "[]".to_string())
            }
        } else { params.watch_paths.clone() };
        // 默认值保持与放开参数之前一致（不传 = 旧行为）
        let wi = params.watch_include.as_deref().unwrap_or("*");
        let wx = params.watch_exclude.clone().unwrap_or_else(|| DEFAULT_WATCH_EXCLUDE.to_string());
        let en = params.enabled.unwrap_or(true);
        let sft = params.show_file_tree.unwrap_or(false);
        let open_enabled = params.open_enabled.unwrap_or(false);
        let open_port = params.open_port.unwrap_or(0);
        validate_open_port(open_port)?;
        ensure_open_port_unique_in_project(conn, &params.project_id, open_enabled, open_port, None)?;
        // 开机启动：不传 = 关闭；boot_check 必须是受支持的 JSON（空串 = 无检查）
        let boot_enabled = params.boot_enabled.unwrap_or(false);
        let boot_order = params.boot_order.unwrap_or(0);
        let boot_check = crate::core::boot::normalize_check(params.boot_check.as_deref().unwrap_or(""))?;
        let boot_required = params.boot_required.unwrap_or(false);
        let boot_credential_mode = crate::core::boot::BootMode::parse(
            params.boot_credential_mode.as_deref().unwrap_or("s4u"),
        )?.as_str().to_string();
        let health_check = crate::core::health::normalize(
            params.health_check.as_deref().unwrap_or(""),
        )?;
        // 不传 = 阻断：这是开关上线之前所有服务的既有行为
        let health_required = params.health_required.unwrap_or(true);
        // 不传 = 开启：这是本次改动之前所有服务的既有行为
        let crash_restart = params.crash_restart.unwrap_or(true);
        // 重启前构建：不传 = 不构建；超时默认 600 秒（0 = 不限）
        let build_command = params.build_command.as_deref().unwrap_or("").trim().to_string();
        let build_timeout_secs = params.build_timeout_secs
            .unwrap_or(crate::models::DEFAULT_BUILD_TIMEOUT_SECS);
        validate_build_timeout(build_timeout_secs)?;
        conn.execute(
            &format!(
                "INSERT INTO services ({}) VALUES ({})",
                crate::database::SERVICE_COLUMNS,
                crate::database::named_placeholders(crate::database::SERVICE_COLUMNS),
            ),
            rusqlite::named_params! {
                ":id": id, ":project_id": params.project_id, ":name": params.name.trim(),
                ":command": params.command, ":cwd": cwd, ":watch_paths": wp,
                ":watch_include": wi, ":watch_exclude": wx, ":env_vars": params.env_vars,
                ":restart_mode": params.restart_mode,
                // 两个展示开关：默认"启用 + 不显示文件树"，面板新建时按用户勾的走
                ":enabled": en, ":show_file_tree": sft,
                ":open_enabled": if open_enabled { 1 } else { 0 }, ":open_port": open_port,
                ":sort_index": max_sort + 1, ":tool_commands": tool_commands,
                ":build_command": build_command, ":build_timeout_secs": build_timeout_secs,
                ":boot_enabled": boot_enabled, ":boot_order": boot_order,
                ":boot_check": boot_check, ":boot_required": boot_required,
                ":boot_credential_mode": boot_credential_mode,
                ":health_check": health_check,
                ":health_required": if health_required { 1 } else { 0 },
                ":crash_restart": if crash_restart { 1 } else { 0 },
            },
        ).map_err(|e| format!("添加服务失败: {}", e))?;
        Ok(Service {
            id, project_id: params.project_id.clone(), name: params.name.trim().to_string(), command: params.command.clone(),
            cwd: cwd.to_string(), watch_paths: wp, watch_include: wi.into(), watch_exclude: wx,
            env_vars: params.env_vars.clone(), restart_mode: params.restart_mode, enabled: en,
            show_file_tree: sft, open_enabled, open_port,
            sort_index: max_sort + 1,
            tool_commands: tool_commands.to_string(),
            build_command, build_timeout_secs,
            boot_enabled, boot_order, boot_check, boot_required, boot_credential_mode, health_check,
            health_required, crash_restart,
        })
    })
}

/// MCP 创建服务后的重启策略覆盖（模板路径）。
///
/// 只改 `restart_mode`：服务刚创建，尚未启动/挂监听，不需要走 `update_service` 的
/// 全量校验、manifest 同步与监听热刷新。界面创建路径不经过这里。
pub(crate) fn set_service_restart_mode(
    db: &Database,
    service_id: &str,
    mode: i32,
) -> Result<(), String> {
    if !(0..=3).contains(&mode) {
        return Err(
            "restart_mode 只能是 0（关闭）、1（确认重启）、2（自动重启）或 3（仅 AI 修改后重启）"
                .into(),
        );
    }
    db.with_conn(|conn| {
        let affected = conn
            .execute(
                "UPDATE services SET restart_mode=?1 WHERE id=?2",
                rusqlite::params![mode, service_id],
            )
            .map_err(|e| format!("更新服务重启策略失败: {}", e))?;
        if affected == 0 {
            return Err("服务不存在".into());
        }
        Ok(())
    })
}

/// MCP 创建服务后的目录树展示覆盖（模板路径）。
///
/// 只改 `show_file_tree`：服务刚创建，尚未启动/挂监听；模板里的值可能来自别的
/// 项目（如中间件模板带着目录树），AI 需要按当前服务类型重新判断。
pub(crate) fn set_service_show_file_tree(
    db: &Database,
    service_id: &str,
    show: bool,
) -> Result<(), String> {
    db.with_conn(|conn| {
        let affected = conn
            .execute(
                "UPDATE services SET show_file_tree=?1 WHERE id=?2",
                rusqlite::params![if show { 1 } else { 0 }, service_id],
            )
            .map_err(|e| format!("更新服务目录树设置失败: {}", e))?;
        if affected == 0 {
            return Err("服务不存在".into());
        }
        Ok(())
    })
}

/// MCP 创建服务后的浏览器打开设置覆盖（模板路径）。
///
/// 只改 `open_enabled/open_port`：服务刚创建，尚未启动/挂监听；仍走端口合法性与
/// 项目内唯一性校验，避免 AI 把错误端口写进库。界面创建路径不经过这里。
pub(crate) fn set_service_open_settings(
    db: &Database,
    service_id: &str,
    enabled: bool,
    port: i32,
) -> Result<(), String> {
    validate_open_port(port)?;
    db.with_conn(|conn| {
        let project_id: String = conn
            .query_row(
                "SELECT project_id FROM services WHERE id=?1",
                [service_id],
                |r| r.get(0),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => "服务不存在".to_string(),
                other => format!("读取服务所属项目失败: {}", other),
            })?;
        ensure_open_port_unique_in_project(conn, &project_id, enabled, port, Some(service_id))?;
        let affected = conn
            .execute(
                "UPDATE services SET open_enabled=?1, open_port=?2 WHERE id=?3",
                rusqlite::params![if enabled { 1 } else { 0 }, port, service_id],
            )
            .map_err(|e| format!("更新服务浏览器打开设置失败: {}", e))?;
        if affected == 0 {
            return Err("服务不存在".into());
        }
        Ok(())
    })
}

/// `update_service` 的结果：保存本身已经成功，附带"文件监听热刷新"的真实结果。
///
/// 为什么要一个结构体而不是 `Ok(())`：热刷新失败是**部分成功**——配置已经落库，
/// 只是当前这次监听没跟上。原实现把它降级成 `Ok(())` + 一条日志，界面照报"已保存"，
/// 用户改文件毫无反应（CQ-35）；这正是 `file_watcher.rs` 刚把同一条结论从
/// `log::warn + Ok(())` 改成 `Err` 要消灭的失败模式。
#[derive(Serialize)]
pub struct UpdateServiceResult {
    pub watch_refreshed: bool,
    /// 未刷新时的原因（`watch_refreshed=false` 时才有内容）
    pub watch_error: String,
    /// 开机启动 manifest 同步失败的原因（空 = 成功）
    pub boot_manifest_error: String,
}

/// 更新服务配置。
///
/// 异步 + spawn_blocking：DB 写入之后会 `refresh_service_watch`，它要
/// `stop_watching`（**join 监听线程**，最长约 200ms）并按路径重新 `notify::watch`。
/// 同步执行时这段工作内联在 IPC 请求路径上，保存配置会出现可感的停顿。
#[tauri::command]
pub async fn update_service(
    app: tauri::AppHandle,
    params: UpdateServiceParams,
) -> Result<UpdateServiceResult, String> {
    if params.id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    if params.name.trim().is_empty() { return Err("名称不能为空".into()); }
    if params.command.trim().is_empty() { return Err("命令不能为空".into()); }
    validate_tool_commands(&params.tool_commands)?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let cwd = params.cwd.replace('\\', "/");
        // 同 add_service：配置目录会进入文件访问白名单，保存前必须过收口校验
        // （监听路径为"跟随工作目录"的兜底值时不校验——见 validate_config_dirs）
        validate_config_dirs(&state.db, &state.paths, &cwd, &params.watch_paths)?;
        let tool_commands = if params.tool_commands.trim().is_empty() { "[]".to_string() } else { params.tool_commands.clone() };
        // boot_check / 凭据模式与添加路径同一套校验：非法值不落库
        crate::core::boot::normalize_check(&params.boot_check)?;
        crate::core::boot::BootMode::parse(
            if params.boot_credential_mode.trim().is_empty() { "s4u" } else { &params.boot_credential_mode },
        )?;
        let project_id = write_service_update(&state.db, &params, &cwd, &tool_commands)?;
        // 崩溃自动重启开关对**正在运行**的实例立即生效（不必等下次重启）。
        // 不传（None）= 保持原值，此时也不该改动运行中的状态。
        if let Some(enabled) = params.crash_restart {
            state.process_mgr.set_crash_restart(&params.id, enabled);
        }
        // 配置保存成功：若该服务正在被监听，用新配置热刷新（路径/排除/模式变更立即生效）。
        // 刷新失败**不阻塞保存**（配置已经落库，监听下次项目级启停时会自然重建），
        // 但也不吞掉结论——如实回传给界面，让它提示"已保存，但监听未生效"（CQ-35）
        let (watch_refreshed, watch_error) =
            match crate::commands::watcher::refresh_service_watch(app.clone(), &state, &project_id, &params.id) {
                Ok(()) => (true, String::new()),
                Err(e) => {
                    log::warn!("更新服务后刷新文件监听失败: {}", e);
                    (false, e)
                }
            };
        // 开机启动配置变更 → 重写 manifest（配置已落库；失败作为部分成功回传）
        let boot_manifest_error = match crate::core::boot::sync_all_manifests(&state.db) {
            Ok(_) => {
                crate::commands::boot::reload_all_if_running();
                String::new()
            }
            Err(e) => {
                log::warn!("更新服务后同步开机启动 manifest 失败: {}", e);
                e
            }
        };
        Ok(UpdateServiceResult { watch_refreshed, watch_error, boot_manifest_error })
    }).await.map_err(|e| format!("更新服务任务失败: {}", e))?
}

/// 更新服务行（只有 Database 依赖，便于测试）。
///
/// 返回该服务所属项目 id（调用方据此刷新文件监听）。"监听路径跟随工作目录"的兜底逻辑
/// 也在这里：`watch_paths` 为空/`[]`，或仍等于旧 cwd 的拼接值时，自动跟随新 cwd。
pub(crate) fn write_service_update(
    db: &Database,
    params: &UpdateServiceParams,
    cwd: &str,
    tool_commands: &str,
) -> Result<String, String> {
    db.with_conn(|conn| {
        let en = if params.enabled { 1 } else { 0 };
        let sft = if params.show_file_tree { 1 } else { 0 };
        validate_open_port(params.open_port)?;
        struct ExistingService {
            cwd: String,
            project_id: String,
            health_check: String,
            health_required: i32,
            crash_restart: i32,
            build_command: String,
            build_timeout_secs: i64,
        }
        let old = conn.query_row(
            "SELECT cwd, project_id, health_check, health_required, crash_restart, \
                    build_command, build_timeout_secs FROM services WHERE id=?1",
            [&params.id],
            |r| Ok(ExistingService {
                cwd: r.get("cwd")?,
                project_id: r.get("project_id")?,
                health_check: r.get("health_check")?,
                health_required: r.get("health_required")?,
                crash_restart: r.get("crash_restart")?,
                build_command: r.get("build_command")?,
                build_timeout_secs: r.get("build_timeout_secs")?,
            }),
        ).map_err(|e| format!("查询服务失败: {}", e))?;
        ensure_open_port_unique_in_project(
            conn, &old.project_id, params.open_enabled, params.open_port, Some(&params.id),
        )?;
        let default_old = serde_json::to_string(&vec![old.cwd.clone()]).unwrap_or_default();
        let wp = if params.watch_paths.trim().is_empty() || params.watch_paths.trim() == "[]" {
            if cwd.is_empty() { "[]".to_string() } else {
                serde_json::to_string(&vec![cwd.to_string()]).unwrap_or_else(|_| "[]".to_string())
            }
        } else if params.watch_paths.trim() == default_old {
            // 监听路径仍等于"旧 cwd 拼接值" → 跟随新工作目录更新
            serde_json::to_string(&vec![cwd.to_string()]).unwrap_or_else(|_| params.watch_paths.clone())
        } else {
            params.watch_paths.clone()
        };
        // 先归一化 boot_check 再写：保存入口与 manifest 生成共用同一套判据
        let boot_check = crate::core::boot::normalize_check(&params.boot_check)?;
        let boot_mode_raw = if params.boot_credential_mode.trim().is_empty() {
            "s4u"
        } else {
            params.boot_credential_mode.as_str()
        };
        let boot_credential_mode = crate::core::boot::BootMode::parse(boot_mode_raw)?.as_str().to_string();
        let health_check = match &params.health_check {
            Some(raw) => crate::core::health::normalize(raw)?,
            None => old.health_check.clone(),
        };
        // 不传 = 保持原值（同 health_check / crash_restart 的口径）
        let health_required = params.health_required.unwrap_or(old.health_required != 0);
        // 不传 = 保持原值：旧前端/MCP 的全量更新不应把用户的关闭状态重置回开启
        let crash_restart = params.crash_restart.unwrap_or(old.crash_restart != 0);
        // 重启前构建：不传 = 保持原值（同 health_check / crash_restart 的口径）
        let build_command = match &params.build_command {
            Some(raw) => raw.trim().to_string(),
            None => old.build_command.clone(),
        };
        let build_timeout_secs = params.build_timeout_secs.unwrap_or(old.build_timeout_secs);
        validate_build_timeout(build_timeout_secs)?;
        let affected = conn.execute(
            &format!(
                "UPDATE services SET {} WHERE id=:id",
                crate::database::named_assignments(crate::database::SERVICE_UPDATABLE_COLUMNS),
            ),
            rusqlite::named_params! {
                ":name": params.name.trim(), ":command": params.command, ":cwd": cwd,
                ":watch_paths": wp, ":watch_include": params.watch_include,
                ":watch_exclude": params.watch_exclude, ":env_vars": params.env_vars,
                ":restart_mode": params.restart_mode, ":enabled": en,
                ":show_file_tree": sft,
                ":open_enabled": if params.open_enabled { 1 } else { 0 },
                ":open_port": params.open_port,
                ":tool_commands": tool_commands,
                ":build_command": build_command, ":build_timeout_secs": build_timeout_secs,
                ":boot_enabled": params.boot_enabled, ":boot_order": params.boot_order,
                ":boot_check": boot_check, ":boot_required": params.boot_required,
                ":boot_credential_mode": boot_credential_mode,
                ":health_check": health_check,
                ":health_required": if health_required { 1 } else { 0 },
                ":crash_restart": if crash_restart { 1 } else { 0 },
                ":id": params.id,
            },
        ).map_err(|e| format!("更新服务失败: {}", e))?;
        if affected == 0 { return Err("服务不存在".into()); }
        Ok(old.project_id)
    })
}

/// 删除服务行（只有 Database 依赖，便于测试；进程停止与监听清理由命令侧负责）
pub(crate) fn delete_service_row(db: &Database, id: &str) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute("DELETE FROM services WHERE id=?1", [id]).map_err(|e| format!("删除服务失败: {}", e))?;
        Ok(())
    })
}

/// 按给定顺序重写 sort_index（只有 Database 依赖，便于测试）。
///
/// 语义：只写属于 `project_id` 的 id（外来 id 跳过，防御跨项目写入）；下标按**实际写入的
/// 条数**连续递增（不是 `ordered_ids` 的下标）——这样前端只传来完整列表时结果一致，
/// 传来部分列表（如只拖动其中几项）也不会在项目内留下空洞或撞号。
pub(crate) fn write_service_order(
    db: &Database,
    project_id: &str,
    ordered_ids: &[String],
) -> Result<(), String> {
    db.with_conn_mut(|conn| {
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {}", e))?;
        // 校验 id 归属：只更新该项目下的服务，防御跨项目写入
        let mut stmt = tx.prepare("SELECT id FROM services WHERE project_id=?1")
            .map_err(|e| format!("查询服务失败: {}", e))?;
        let existing: std::collections::HashSet<String> = stmt.query_map([project_id], |r| r.get::<_, String>(0))
            .map_err(|e| format!("查询服务失败: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("查询服务失败: {}", e))?;
        drop(stmt);
        let mut next_index: i32 = 0;
        for id in ordered_ids.iter() {
            if !existing.contains(id) { continue; }
            tx.execute("UPDATE services SET sort_index=?1 WHERE id=?2", rusqlite::params![next_index, id])
                .map_err(|e| format!("更新服务排序失败: {}", e))?;
            next_index += 1;
        }
        tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
        Ok(())
    })
}

/// 重排项目服务顺序（ordered_ids 为新的展示顺序，sort_index 按序重写）
#[tauri::command]
pub fn reorder_services(state: State<AppState>, project_id: String, ordered_ids: Vec<String>) -> Result<(), String> {
    if project_id.trim().is_empty() { return Err("项目ID不能为空".into()); }
    write_service_order(&state.db, &project_id, &ordered_ids)
}

/// 删除服务
///
/// 异步 + spawn_blocking：内部要停进程（taskkill + 超时等待，最坏数秒），
/// 同步命令会跑在 IPC/事件循环线程上，导致界面在这期间完全无响应
#[tauri::command]
pub async fn delete_service(app: tauri::AppHandle, id: String) -> Result<DeleteResult, String> {
    if id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 1. 查所属项目（文件监听以项目为维度；服务不存在时容忍跳过监听清理）。
        // **"没有这一行"与"查询本身失败"必须分开**（CQ-31）：原实现用 `.ok()` 把两者都
        // 变成一个 None，于是查库故障时第 4 步的监听清理被整个跳过——监听线程仍在，
        // 之后会对一个已删除的服务弹「需要重启 X」，用户点了必然失败，而日志里没有线索
        // （同函数另两处失败都有 warn）。故障就上报，让用户重试一次即可，别留下孤儿监听。
        let (project_id, service_name): (Option<String>, Option<String>) = state.db.with_conn(|conn| {
            match conn.query_row(
                "SELECT project_id, name FROM services WHERE id=?1",
                [&id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            ) {
                Ok((pid, name)) => Ok((Some(pid), Some(name))),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok((None, None)),
                Err(e) => Err(format!("查询服务所属项目失败: {}", e)),
            }
        })?;
        let display_name = service_name.unwrap_or_else(|| id.clone());
        // 2. 停止运行中的进程（进程 key = service_id，锁外执行避免阻塞 DB 操作）。
        // 失败必须带回前端：服务记录删掉后界面上再没有入口，用户只能在现场处理。
        // 仍继续删除，残留进程由 Job Object 在应用退出时兜底。
        // 开机启动器拥有的服务不在本地进程表里，必须单独经 runner 停止。
        let mut stop_warnings = Vec::new();
        if let Err(e) = crate::commands::boot::stop_boot_service(&id) {
            log::warn!("删除服务 {} 时停止开机启动器进程失败：{}", id, e);
            stop_warnings.push(format!("「{}」停止开机启动实例失败：{}", display_name, e));
        }
        if let Err(e) = state.process_mgr.stop(&id) {
            log::warn!("删除服务 {} 时停止进程失败（进程可能残留至应用退出）：{}", id, e);
            stop_warnings.push(format!("「{}」停止本地进程失败：{}", display_name, e));
        }
        // 3. 删除数据库记录
        delete_service_row(&state.db, &id)?;
        // 3.5 删除后重写开机启动 manifest：否则 next boot 还会启动一个界面上已经
        // 不存在的服务（runner 的 Job Object 也再也找不到它的停止入口）
        if let Err(e) = crate::core::boot::sync_all_manifests(&state.db) {
            log::warn!("删除服务后同步开机启动 manifest 失败: {}", e);
        } else {
            crate::commands::boot::reload_all_if_running();
        }
        // 4. 从文件监听中移除该服务（避免残留监听对已删除服务弹"重启"框）
        if let Some(pid) = project_id {
            // app 已被 state 借用，这里传克隆句柄（AppHandle 克隆是廉价的引用计数）
            if let Err(e) = crate::commands::watcher::remove_service_watch(app.clone(), &state, &pid, &id) {
                log::warn!("删除服务后清理文件监听失败: {}", e);
            }
        }
        Ok(DeleteResult { stop_warnings })
    }).await.map_err(|e| format!("删除服务任务失败: {}", e))?
}

// ─── 服务模板（跨项目复用） ─────────────────────────────────

/// 查询全部服务模板（按 sort_index 排序，与拖拽重排一致）
#[tauri::command]
pub fn get_service_templates(state: State<AppState>) -> Result<Vec<ServiceTemplate>, String> {
    state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, open_tool_id, crash_restart, created_at
             FROM service_templates ORDER BY sort_index, name"
        ).map_err(|e| format!("查询模板失败: {}", e))?;
        let rows = stmt.query_map([], |row| Ok(ServiceTemplate {
            // 按列名取值（不是下标）：SELECT 列表换序不会静默错列，见 database::SERVICE_COLUMNS 的说明
            id: row.get("id")?,
            name: row.get("name")?,
            command: row.get("command")?,
            cwd: row.get("cwd")?,
            watch_paths: row.get("watch_paths")?,
            watch_include: row.get("watch_include")?,
            watch_exclude: row.get("watch_exclude")?,
            env_vars: row.get("env_vars")?,
            restart_mode: row.get("restart_mode")?,
            enabled: row.get("enabled")?,
            show_file_tree: row.get("show_file_tree")?,
            open_enabled: row.get::<_, i32>("open_enabled")? != 0,
            open_port: row.get("open_port")?,
            tool_commands: row.get("tool_commands")?,
            build_command: row.get("build_command")?,
            build_timeout_secs: row.get("build_timeout_secs")?,
            open_tool_id: row.get("open_tool_id")?,
            crash_restart: row.get::<_, i32>("crash_restart")? != 0,
            created_at: row.get("created_at")?,
        })).map_err(|e| format!("查询模板失败: {}", e))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| format!("查询模板失败: {}", e))
    })
}

/// 把项目里的服务保存为模板（值拷贝，不关联原项目，可重复保存产生多个副本）
#[tauri::command]
pub fn save_service_as_template(state: State<AppState>, service_id: String) -> Result<ServiceTemplate, String> {
    save_service_as_template_impl(&state.db, &service_id)
}

/// 核心逻辑（只依赖 `Database`，测试走这里）：服务 → 模板的值拷贝。
pub(crate) fn save_service_as_template_impl(db: &Database, service_id: &str) -> Result<ServiceTemplate, String> {
    if service_id.trim().is_empty() { return Err("服务ID不能为空".into()); }
    db.with_conn(|conn| {
        let t = conn.query_row(
            "SELECT name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, crash_restart
             FROM services WHERE id=?1",
            [service_id],
            |row| Ok((
                row.get::<_, String>("name")?,
                row.get::<_, String>("command")?,
                row.get::<_, String>("cwd")?,
                row.get::<_, String>("watch_paths")?,
                row.get::<_, String>("watch_include")?,
                row.get::<_, String>("watch_exclude")?,
                row.get::<_, String>("env_vars")?,
                row.get::<_, i32>("restart_mode")?,
                row.get::<_, bool>("enabled")?,
                row.get::<_, bool>("show_file_tree")?,
                row.get::<_, bool>("open_enabled")?,
                row.get::<_, i32>("open_port")?,
                row.get::<_, String>("tool_commands")?,
                row.get::<_, String>("build_command")?,
                row.get::<_, i64>("build_timeout_secs")?,
                row.get::<_, i32>("crash_restart")? != 0,
            )),
        ).map_err(|e| format!("服务不存在: {}", e))?;
        let (name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, crash_restart) = t;
        // 模板随服务带走当前绑定的打开工具（从模板添加服务时复制为新服务绑定）
        let open_tool_id: String = conn.query_row(
            "SELECT tool_id FROM service_open_tools WHERE service_id=?1", [service_id],
            |r| r.get("tool_id"),
        ).unwrap_or_default();

        let id = uuid::Uuid::new_v4().to_string();
        let en = if enabled { 1 } else { 0 };
        let sft = if show_file_tree { 1 } else { 0 };
        conn.execute(
            &format!(
                "INSERT INTO service_templates ({}) VALUES ({})",
                crate::database::SERVICE_TEMPLATE_COLUMNS,
                crate::database::named_placeholders(crate::database::SERVICE_TEMPLATE_COLUMNS),
            ),
            rusqlite::named_params! {
                ":id": id, ":name": name, ":command": command, ":cwd": cwd,
                ":watch_paths": watch_paths, ":watch_include": watch_include,
                ":watch_exclude": watch_exclude, ":env_vars": env_vars,
                ":restart_mode": restart_mode, ":enabled": en, ":show_file_tree": sft,
                ":open_enabled": if open_enabled { 1 } else { 0 }, ":open_port": open_port,
                // 「另存为模板」固定落 0（模板库「新建」接在末尾，见那里的说明）
                ":sort_index": 0, ":tool_commands": tool_commands,
                ":build_command": build_command, ":build_timeout_secs": build_timeout_secs,
                ":open_tool_id": open_tool_id,
                ":crash_restart": if crash_restart { 1 } else { 0 },
            },
        ).map_err(|e| format!("保存模板失败: {}", e))?;
        // 回读真实创建时间（原实现返回空串，与查询接口的返回不一致）
        let created_at: String = conn
            .query_row("SELECT created_at FROM service_templates WHERE id=?1", [&id], |r| r.get(0))
            .unwrap_or_default();
        Ok(ServiceTemplate {
            id, name, command, cwd, watch_paths, watch_include, watch_exclude,
            env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port,
            tool_commands, build_command, build_timeout_secs, open_tool_id, crash_restart,
            created_at,
        })
    })
}

/// 从模板添加服务到项目（值拷贝模板全部配置，模板不受影响）
#[tauri::command]
pub fn add_service_from_template(
    state: State<AppState>,
    project_id: String,
    template_id: String,
) -> Result<Service, String> {
    add_service_from_template_impl(&state.db, &state.paths, &project_id, &template_id)
}

/// 核心逻辑（只依赖 `Database` / `PathAllowlist`，命令签名带 State 构造不出来，测试走这里）。
fn add_service_from_template_impl(
    db: &Database,
    paths: &PathAllowlist,
    project_id: &str,
    template_id: &str,
) -> Result<Service, String> {
    // 取模板行 + 白名单收口，**必须在取 DB 锁之前**。
    //
    // 为什么不能放进下面的 `with_conn_mut` 闭包：`ensure_config_dir_allowed` 内部会调
    // `registered_dirs` → `state.db.with_conn`，而 `Database::conn` 是不可重入的
    // `std::sync::Mutex`——同一线程在闭包内再取同一把锁是**永久死锁**（不是报错），
    // 且守卫永不释放 → 之后所有查库命令一起卡死、界面冻结，只能杀进程。
    // 校验用的就是下面这组值，故收口与取值同源（不存在校验后被换掉的窗口）。
    //
    // 模板里的目录同样是"即将进入白名单的根"：套用同一套收口（历史模板值视为已授权，
    // 但驱动器根/系统目录一律拒绝——模板可能是从别处导入或被写坏的）
    let t = db.with_conn(|conn| {
        conn.query_row(
            "SELECT name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, open_tool_id, crash_restart
             FROM service_templates WHERE id=?1",
            [template_id],
            |row| Ok((
                row.get::<_, String>("name")?,
                row.get::<_, String>("command")?,
                row.get::<_, String>("cwd")?,
                row.get::<_, String>("watch_paths")?,
                row.get::<_, String>("watch_include")?,
                row.get::<_, String>("watch_exclude")?,
                row.get::<_, String>("env_vars")?,
                row.get::<_, i32>("restart_mode")?,
                row.get::<_, bool>("enabled")?,
                row.get::<_, bool>("show_file_tree")?,
                row.get::<_, bool>("open_enabled")?,
                row.get::<_, i32>("open_port")?,
                row.get::<_, String>("tool_commands")?,
                row.get::<_, String>("build_command")?,
                row.get::<_, i64>("build_timeout_secs")?,
                row.get::<_, String>("open_tool_id")?,
                row.get::<_, i32>("crash_restart")? != 0,
            )),
        ).map_err(|e| format!("模板不存在: {}", e))
    })?;
    let (name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, open_tool_id, crash_restart) = t;
    validate_open_port(open_port)?;
    validate_config_dirs(db, paths, &cwd, &watch_paths)?;
    // 模板没配工具命令时，同样按模板工作目录的真实项目配置预填（与 add_service 同口径）
    let tool_commands = fill_suggested_tool_commands(&cwd, &tool_commands);

    db.with_conn_mut(|conn| {
        // 事务包裹：服务行 + 打开工具绑定必须原子写入——绑定插入失败（外键等）
        // 若留下已建服务，用户看到的是"服务加进来了但工具绑定丢了"的半成品
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {}", e))?;
        let project_exists: bool = tx.query_row(
            "SELECT COUNT(*) > 0 FROM projects WHERE id=?1", [project_id], |r| r.get(0)
        ).map_err(|e| format!("校验所属项目失败: {}", e))?;
        if !project_exists { return Err("所属项目不存在".into()); }
        ensure_open_port_unique_in_project(&tx, project_id, open_enabled, open_port, None)?;

        let id = uuid::Uuid::new_v4().to_string();
        let max_sort: i32 = tx.query_row(
            "SELECT COALESCE(MAX(sort_index), -1) FROM services WHERE project_id=?1",
            [project_id], |r| r.get(0)
        ).map_err(|e| format!("读取服务排序失败: {}", e))?;
        let en = if enabled { 1 } else { 0 };
        let sft = if show_file_tree { 1 } else { 0 };
        tx.execute(
            &format!(
                "INSERT INTO services ({}) VALUES ({})",
                crate::database::SERVICE_COLUMNS,
                crate::database::named_placeholders(crate::database::SERVICE_COLUMNS),
            ),
            rusqlite::named_params! {
                ":id": id, ":project_id": project_id, ":name": name, ":command": command,
                ":cwd": cwd, ":watch_paths": watch_paths, ":watch_include": watch_include,
                ":watch_exclude": watch_exclude, ":env_vars": env_vars,
                ":restart_mode": restart_mode, ":enabled": en, ":show_file_tree": sft,
                ":open_enabled": if open_enabled { 1 } else { 0 }, ":open_port": open_port,
                ":sort_index": max_sort + 1, ":tool_commands": tool_commands,
                // 重启前构建随模板复制（与启动命令配套）
                ":build_command": build_command, ":build_timeout_secs": build_timeout_secs,
                // 模板不携带开机启动：从模板添加的服务默认不参与登录前启动
                ":boot_enabled": 0, ":boot_order": 0, ":boot_check": "", ":boot_required": 0,
                ":boot_credential_mode": "s4u",
                // 模板暂不携带就绪检查；新服务从"进程存活即就绪"开始
                ":health_check": "",
                // 没有检查时阻断开关无意义；取默认"阻断"，与新建服务一致
                ":health_required": 1,
                // 崩溃自动重启开关随模板复制（模板编辑面板可配置）
                ":crash_restart": if crash_restart { 1 } else { 0 },
            },
        ).map_err(|e| format!("添加服务失败: {}", e))?;
        // 模板携带的默认打开工具 → 复制为新服务的绑定（工具已被删除时跳过，避免外键失败）
        if !open_tool_id.is_empty() {
            let tool_exists: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM open_tools WHERE id=?1", [&open_tool_id], |r| r.get(0)
            ).map_err(|e| format!("校验打开工具失败: {}", e))?;
            if tool_exists {
                tx.execute(
                    "INSERT OR REPLACE INTO service_open_tools (service_id, tool_id) VALUES (?1,?2)",
                    rusqlite::params![id, open_tool_id],
                ).map_err(|e| format!("复制模板打开工具失败: {}", e))?;
            }
        }
        tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
        Ok(Service {
            id, project_id: project_id.to_string(), name, command, cwd, watch_paths, watch_include, watch_exclude,
            env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port,
            sort_index: max_sort + 1, tool_commands, build_command, build_timeout_secs,
            boot_enabled: false, boot_order: 0, boot_check: String::new(), boot_required: false,
            boot_credential_mode: "s4u".into(), health_check: String::new(),
            health_required: true, crash_restart,
        })
    })
}

/// 重排服务模板顺序（ordered_ids 为新的展示顺序，sort_index 按序重写）
#[tauri::command]
pub fn reorder_service_templates(state: State<AppState>, ordered_ids: Vec<String>) -> Result<(), String> {
    state.db.with_conn_mut(|conn| {
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {}", e))?;
        let mut stmt = tx.prepare("SELECT id FROM service_templates")
            .map_err(|e| format!("查询模板失败: {}", e))?;
        let existing: std::collections::HashSet<String> = stmt.query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("查询模板失败: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("查询模板失败: {}", e))?;
        drop(stmt);
        for (i, id) in ordered_ids.iter().enumerate() {
            if !existing.contains(id) { continue; }
            tx.execute("UPDATE service_templates SET sort_index=?1 WHERE id=?2", rusqlite::params![i as i32, id])
                .map_err(|e| format!("更新模板排序失败: {}", e))?;
        }
        tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
        Ok(())
    })
}

/// 删除服务模板
#[tauri::command]
pub fn delete_service_template(state: State<AppState>, id: String) -> Result<(), String> {
    if id.trim().is_empty() { return Err("模板ID不能为空".into()); }
    state.db.with_conn(|conn| {
        conn.execute("DELETE FROM service_templates WHERE id=?1", [&id])
            .map_err(|e| format!("删除模板失败: {}", e))?;
        Ok(())
    })
}

/// 服务模板更新参数
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateServiceTemplateParams {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub enabled: bool,
    pub show_file_tree: bool,
    /// 旧前端不传 = 关闭；从模板添加服务时复制给新服务
    #[serde(default)]
    pub open_enabled: bool,
    #[serde(default)]
    pub open_port: i32,
    pub tool_commands: String,
    pub open_tool_id: String,
    /// 从模板添加服务时复制的崩溃自动重启开关；不传 = 保持原值
    #[serde(default)]
    pub crash_restart: Option<bool>,
    /// 重启前构建命令；不传 = 保持原值（旧前端不该把已配置的命令清空）
    #[serde(default)]
    pub build_command: Option<String>,
    /// 构建超时（秒）；不传 = 保持原值
    #[serde(default)]
    pub build_timeout_secs: Option<i64>,
}

/// 更新服务模板配置（编辑模板本身，不影响已从模板添加的项目服务）
#[tauri::command]
pub fn update_service_template(
    state: State<AppState>,
    params: UpdateServiceTemplateParams,
) -> Result<(), String> {
    if params.id.trim().is_empty() { return Err("模板ID不能为空".into()); }
    let cwd = params.cwd.replace('\\', "/");
    if params.name.trim().is_empty() { return Err("名称不能为空".into()); }
    if params.command.trim().is_empty() { return Err("命令不能为空".into()); }
    validate_tool_commands(&params.tool_commands)?;
    validate_open_port(params.open_port)?;
    // 模板目录同样进入白名单根集合：套用配置目录收口（见 commands/paths.rs 的"配置路径收口"）
    validate_config_dirs(&state.db, &state.paths, &cwd, &params.watch_paths)?;
    let tool_commands = if params.tool_commands.trim().is_empty() { "[]".to_string() } else { params.tool_commands };
    state.db.with_conn(|conn| {
        let en = if params.enabled { 1 } else { 0 };
        let sft = if params.show_file_tree { 1 } else { 0 };
        // 不传 = 保持原值（旧前端/旧调用点不该把用户的关闭状态重置回开启）
        let old: (i32, String, i64) = conn.query_row(
            "SELECT crash_restart, build_command, build_timeout_secs FROM service_templates WHERE id=?1",
            [&params.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).map_err(|_| "模板不存在".to_string())?;
        let crash_restart: i32 = match params.crash_restart {
            Some(v) => if v { 1 } else { 0 },
            None => old.0,
        };
        let build_command = params.build_command
            .as_ref()
            .map(|s| s.trim().to_string())
            .unwrap_or(old.1);
        let build_timeout_secs = params.build_timeout_secs.unwrap_or(old.2);
        validate_build_timeout(build_timeout_secs)?;
        let affected = conn.execute(
            "UPDATE service_templates SET name=?1, command=?2, cwd=?3, watch_paths=?4, watch_include=?5, watch_exclude=?6, env_vars=?7, restart_mode=?8, enabled=?9, show_file_tree=?10, tool_commands=?11, open_tool_id=?13, open_enabled=?14, open_port=?15, crash_restart=?16, build_command=?17, build_timeout_secs=?18 WHERE id=?12",
            rusqlite::params![params.name.trim(), params.command, cwd, params.watch_paths, params.watch_include, params.watch_exclude, params.env_vars, params.restart_mode, en, sft, tool_commands, params.id, params.open_tool_id, if params.open_enabled { 1 } else { 0 }, params.open_port, crash_restart, build_command, build_timeout_secs],
        ).map_err(|e| format!("更新模板失败: {}", e))?;
        if affected == 0 { return Err("模板不存在".into()); }
        Ok(())
    })
}

/// 新建服务模板参数（与 UpdateServiceTemplateParams 同形，只是没有 id）
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateServiceTemplateParams {
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub enabled: bool,
    pub show_file_tree: bool,
    #[serde(default)]
    pub open_enabled: bool,
    #[serde(default)]
    pub open_port: i32,
    pub tool_commands: String,
    pub open_tool_id: String,
    /// 从模板添加服务时复制的崩溃自动重启开关；不传 = 默认开启
    #[serde(default)]
    pub crash_restart: Option<bool>,
    /// 重启前构建命令；不传 = 不构建
    #[serde(default)]
    pub build_command: Option<String>,
    /// 构建超时（秒）；不传 = 600
    #[serde(default)]
    pub build_timeout_secs: Option<i64>,
}

/// 在模板库里直接新建模板（不必先有服务再"另存为模板"）
#[tauri::command]
pub fn create_service_template(
    state: State<AppState>,
    params: CreateServiceTemplateParams,
) -> Result<ServiceTemplate, String> {
    let name = params.name.trim().to_string();
    if name.is_empty() { return Err("名称不能为空".into()); }
    if params.command.trim().is_empty() { return Err("命令不能为空".into()); }
    validate_tool_commands(&params.tool_commands)?;
    validate_open_port(params.open_port)?;
    let cwd = params.cwd.replace('\\', "/");
    // 与 update_service_template 同一套收口：模板目录同样是"即将进入白名单的根"
    validate_config_dirs(&state.db, &state.paths, &cwd, &params.watch_paths)?;
    let tool_commands = if params.tool_commands.trim().is_empty() { "[]".to_string() } else { params.tool_commands };
    // 监听两项留空 = 用默认，与服务新建同口径。
    //
    // 为什么归一化放后端而不是让前端填：默认排除规则（node_modules / .git / …）的**唯一
    // 来源在后端**，前端复制一份迟早与它漂移（前端的 placeholder 只有 4 行、后端 8 行，
    // 已经不一致了）。编辑模板走 update_service_template，那里直传——所以"就是想清空
    // 排除规则"在编辑路径上照样做得到，不受这里影响。
    let watch_include = if params.watch_include.trim().is_empty() { "*".to_string() } else { params.watch_include };
    let watch_exclude = if params.watch_exclude.trim().is_empty() {
        DEFAULT_WATCH_EXCLUDE.to_string()
    } else {
        params.watch_exclude
    };
    let build_command = params.build_command.as_deref().unwrap_or("").trim().to_string();
    let build_timeout_secs = params.build_timeout_secs
        .unwrap_or(crate::models::DEFAULT_BUILD_TIMEOUT_SECS);
    validate_build_timeout(build_timeout_secs)?;

    state.db.with_conn(|conn| {
        let id = uuid::Uuid::new_v4().to_string();
        let en = if params.enabled { 1 } else { 0 };
        let sft = if params.show_file_tree { 1 } else { 0 };
        let crash_restart = params.crash_restart.unwrap_or(true);
        // 接在排序末尾（视图是 ORDER BY sort_index, name）：新模板出现在列表最后。
        // 另存为模板走的是固定 0，两者位置能区分开——用户刚建的模板在末尾好找
        let next_sort: i32 = conn
            .query_row("SELECT COALESCE(MAX(sort_index), -1) + 1 FROM service_templates", [], |r| r.get(0))
            .unwrap_or(0);
        conn.execute(
            &format!(
                "INSERT INTO service_templates ({}) VALUES ({})",
                crate::database::SERVICE_TEMPLATE_COLUMNS,
                crate::database::named_placeholders(crate::database::SERVICE_TEMPLATE_COLUMNS),
            ),
            rusqlite::named_params! {
                ":id": id, ":name": name, ":command": params.command, ":cwd": cwd,
                ":watch_paths": params.watch_paths, ":watch_include": watch_include,
                ":watch_exclude": watch_exclude, ":env_vars": params.env_vars,
                ":restart_mode": params.restart_mode, ":enabled": en, ":show_file_tree": sft,
                ":open_enabled": if params.open_enabled { 1 } else { 0 }, ":open_port": params.open_port,
                ":sort_index": next_sort, ":tool_commands": tool_commands,
                ":build_command": build_command, ":build_timeout_secs": build_timeout_secs,
                ":open_tool_id": params.open_tool_id,
                ":crash_restart": if crash_restart { 1 } else { 0 },
            },
        ).map_err(|e| format!("新建模板失败: {}", e))?;
        let created_at: String = conn
            .query_row("SELECT created_at FROM service_templates WHERE id=?1", [&id], |r| r.get(0))
            .unwrap_or_default();
        Ok(ServiceTemplate {
            id,
            name,
            command: params.command,
            cwd,
            watch_paths: params.watch_paths,
            watch_include,
            watch_exclude,
            env_vars: params.env_vars,
            restart_mode: params.restart_mode,
            enabled: params.enabled,
            show_file_tree: params.show_file_tree,
            open_enabled: params.open_enabled,
            open_port: params.open_port,
            tool_commands,
            build_command,
            build_timeout_secs,
            open_tool_id: params.open_tool_id,
            crash_restart,
            created_at,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::paths::PathAllowlist;
    use crate::database::{init_schema, Database};

    /// 内存库 + 一个项目行（ARCH-4：这几条 SQL 路径此前零测试）
    fn test_db() -> Database {
        let conn = rusqlite::Connection::open_in_memory().expect("内存库");
        init_schema(&conn).expect("建表");
        conn.execute(
            "INSERT INTO projects (id, name, path, sort_index, created_at) VALUES ('p1','P','C:/p',0,'t')",
            [],
        ).expect("插入项目");
        Database::from_connection(conn)
    }

    fn add_params(name: &str, cwd: &str) -> AddServiceParams {
        AddServiceParams {
            project_id: "p1".into(),
            name: name.into(),
            command: "npm run dev".into(),
            cwd: cwd.into(),
            watch_paths: String::new(),
            env_vars: String::new(),
            restart_mode: 1,
            tool_commands: String::new(),
            build_command: None,
            build_timeout_secs: None,
            watch_include: None,
            watch_exclude: None,
            enabled: None,
            show_file_tree: None,
            open_enabled: None,
            open_port: None,
            boot_enabled: None,
            boot_order: None,
            boot_check: None,
            boot_required: None,
            boot_credential_mode: None,
            health_check: None,
            health_required: None,
            crash_restart: None,
        }
    }

    /// 空工作目录必须在创建入口就拒绝：否则服务能顺利建出来，直到点启动才报
    /// "工作目录为空"（core::process::start），用户还以为创建成功了。
    #[test]
    fn insert_service_row_rejects_empty_cwd() {
        let db = test_db();
        let err = insert_service_row(&db, &add_params("S", ""), "", "[]")
            .expect_err("空 cwd 不得落库");
        assert!(err.contains("工作目录"), "错误要说明原因: {}", err);
        assert!(
            insert_service_row(&db, &add_params("S2", "  "), "  ", "[]").is_err(),
            "纯空白同样拒绝"
        );
    }

    /// 创建服务时按工作目录的真实项目配置预填常用工具命令
    /// （AI 直接 add_service 不经过编辑面板，只靠工具描述引导 AI 自己填
    /// toolCommands 实测经常为空；目录里有 package.json 才按真实 scripts 预填）。
    #[test]
    fn insert_service_row_fills_suggested_tool_commands() {
        let db = test_db();
        let dir = std::env::temp_dir()
            .join(format!("nexus-svc-sugg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"dev":"vite","build":"vite build","test":"vitest"}}"#,
        )
        .expect("写 package.json");
        let cwd = dir.to_string_lossy().replace('\\', "/");

        let svc = insert_service_row(&db, &add_params("S", &cwd), &cwd, "[]")
            .expect("插入服务");
        let cmds: Vec<crate::models::ToolCommand> =
            serde_json::from_str(&svc.tool_commands).expect("工具命令应是合法 JSON");
        assert!(
            cmds.iter().any(|c| c.command == "npm run build"),
            "有 package.json 的目录应预填真实构建脚本，实际: {}",
            svc.tool_commands
        );
        assert!(cmds.iter().any(|c| c.command == "npm run test"));

        // 显式提供（或用户已在面板里点选）的工具命令不被覆盖
        let custom = r#"[{"id":"x","name":"自定义","command":"echo hi"}]"#;
        let svc2 = insert_service_row(&db, &add_params("S2", &cwd), &cwd, custom)
            .expect("插入服务");
        assert_eq!(svc2.tool_commands, custom);

        // 目录里没有可识别的项目配置：保持空列表（不猜）
        let empty_dir = std::env::temp_dir()
            .join(format!("nexus-svc-nosugg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&empty_dir).expect("建临时目录");
        let empty_cwd = empty_dir.to_string_lossy().replace('\\', "/");
        let svc3 = insert_service_row(&db, &add_params("S3", &empty_cwd), &empty_cwd, "[]")
            .expect("插入服务");
        assert_eq!(svc3.tool_commands, "[]");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty_dir);
    }

    /// MCP 从模板创建服务后覆盖 restart_mode：只改这一列，且拒绝越界值。
    #[test]
    fn set_service_restart_mode_updates_row_and_rejects_invalid() {
        let db = test_db();
        let svc = insert_service_row(&db, &add_params("S", "C:/s"), "C:/s", "[]")
            .expect("插入服务");
        assert_eq!(svc.restart_mode, 1);

        set_service_restart_mode(&db, &svc.id, 3).expect("更新为 3");
        let got = db.with_conn(|conn| {
            conn.query_row(
                "SELECT restart_mode FROM services WHERE id=?1",
                [&svc.id],
                |r| r.get::<_, i32>(0),
            )
            .map_err(|e| e.to_string())
        }).expect("读回");
        assert_eq!(got, 3);

        assert!(set_service_restart_mode(&db, &svc.id, 4).is_err(), "越界值必须拒绝");
        assert!(set_service_restart_mode(&db, "missing", 3).is_err(), "服务不存在必须报错");
    }

    /// MCP 从模板创建服务后覆盖目录树展示：只改这一列，服务不存在要报错。
    #[test]
    fn set_service_show_file_tree_updates_row() {
        let db = test_db();
        let svc = insert_service_row(&db, &add_params("S", "C:/s"), "C:/s", "[]")
            .expect("插入服务");
        assert!(!svc.show_file_tree);

        set_service_show_file_tree(&db, &svc.id, true).expect("打开目录树");
        let got = db.with_conn(|conn| {
            conn.query_row(
                "SELECT show_file_tree FROM services WHERE id=?1",
                [&svc.id],
                |r| r.get::<_, i32>(0),
            )
            .map_err(|e| e.to_string())
        }).expect("读回");
        assert_eq!(got, 1);

        set_service_show_file_tree(&db, &svc.id, false).expect("关闭目录树");
        assert!(set_service_show_file_tree(&db, "missing", true).is_err(), "服务不存在必须报错");
    }

    /// MCP 从模板创建服务后覆盖浏览器打开设置：校验端口并写回。
    #[test]
    fn set_service_open_settings_updates_row_and_validates_port() {
        let db = test_db();
        let svc = insert_service_row(&db, &add_params("S", "C:/s"), "C:/s", "[]")
            .expect("插入服务");
        assert!(!svc.open_enabled);
        assert_eq!(svc.open_port, 0);

        set_service_open_settings(&db, &svc.id, true, 3000).expect("更新");
        let got = db.with_conn(|conn| {
            conn.query_row(
                "SELECT open_enabled, open_port FROM services WHERE id=?1",
                [&svc.id],
                |r| Ok((r.get::<_, i32>(0)?, r.get::<_, i32>(1)?)),
            )
            .map_err(|e| e.to_string())
        }).expect("读回");
        assert_eq!(got, (1, 3000));

        assert!(set_service_open_settings(&db, &svc.id, true, 70000).is_err(), "越界端口必须拒绝");
        assert!(set_service_open_settings(&db, "missing", true, 3000).is_err(), "服务不存在必须报错");
    }

    /// 传了监听规则与两个展示开关时按传的走（不传才用默认）。
    ///
    /// 这三项此前在 insert_service_row 里写死——"添加服务"弹窗只能填三个字段，
    /// 其余由后端补，用户想配全得建完再开一次面板。改成服务面板新建后必须能带全，
    /// 这条钉住"传了就生效"，同时上面的 add_params 仍覆盖"不传 = 旧行为"。
    #[test]
    fn test_add_service_accepts_explicit_watch_rules_and_flags() {
        let db = test_db();
        let mut p = add_params("S", "C:/s");
        p.watch_include = Some("*.ts".into());
        p.watch_exclude = Some("dist".into());
        p.enabled = Some(false);
        p.show_file_tree = Some(true);
        p.open_enabled = Some(true);
        p.open_port = Some(3000);
        p.boot_credential_mode = Some("password".into());

        let svc = insert_service_row(&db, &p, "C:/s", "[]").expect("插入服务");
        assert_eq!(svc.watch_include, "*.ts");
        assert_eq!(svc.watch_exclude, "dist");
        assert!(!svc.enabled, "传了 false 就该是不启用");
        assert!(svc.show_file_tree, "传了 true 就该显示文件树");
        assert!(svc.open_enabled, "打开按钮开关应按传入值保存");
        assert_eq!(svc.open_port, 3000, "指定打开端口应按传入值保存");
        assert_eq!(svc.boot_credential_mode, "password", "凭据模式应按传入值保存");
    }

    #[test]
    fn test_open_port_bounds() {
        assert!(validate_open_port(0).is_ok());
        assert!(validate_open_port(65535).is_ok());
        assert!(validate_open_port(-1).is_err());
        assert!(validate_open_port(65536).is_err());

        let db = test_db();
        let mut p = add_params("bad-port", "C:/s");
        p.open_port = Some(70000);
        assert!(insert_service_row(&db, &p, "C:/s", "[]").is_err(), "非法端口不得落库");
    }

    /// 同一项目内两个服务不能声明同一个「打开端口」；更新自己不算冲突。
    #[test]
    fn test_open_port_must_be_unique_within_project() {
        let db = test_db();
        let mut a = add_params("svc-a", "C:/p");
        a.open_enabled = Some(true);
        a.open_port = Some(10001);
        let a = insert_service_row(&db, &a, "C:/p", "[]").expect("第一个服务");

        let mut b = add_params("svc-b", "C:/p");
        b.open_enabled = Some(true);
        b.open_port = Some(10001);
        let err = insert_service_row(&db, &b, "C:/p", "[]")
            .expect_err("同项目重复打开端口必须被拒绝");
        assert!(err.contains("已被本项目服务「svc-a」使用"), "错误要说清被谁用了: {}", err);

        // 更新自己（端口不变）不能把自己当成冲突
        let params = UpdateServiceParams {
            id: a.id.clone(), name: "svc-a".into(), command: "npm run dev".into(),
            cwd: "C:/p".into(), watch_paths: String::new(), watch_include: "*".into(),
            watch_exclude: String::new(), env_vars: String::new(), restart_mode: 1,
            enabled: true, show_file_tree: false, open_enabled: true, open_port: 10001,
            tool_commands: "[]".into(), build_command: None, build_timeout_secs: None,
            boot_enabled: false, boot_order: 0,
            boot_check: String::new(), boot_required: false, boot_credential_mode: "s4u".into(),
            health_check: None,
            health_required: None,
            crash_restart: None,
        };
        assert!(write_service_update(&db, &params, "C:/p", "[]").is_ok(), "更新自己不该报冲突");

        // 把另一个服务改成同一个端口也必须被拒绝
        let mut b2 = add_params("svc-b2", "C:/p");
        b2.open_enabled = Some(true);
        b2.open_port = Some(10002);
        let b2 = insert_service_row(&db, &b2, "C:/p", "[]").unwrap();
        let mut update_b2 = UpdateServiceParams {
            id: b2.id, name: "svc-b2".into(), command: "npm run dev".into(),
            cwd: "C:/p".into(), watch_paths: String::new(), watch_include: "*".into(),
            watch_exclude: String::new(), env_vars: String::new(), restart_mode: 1,
            enabled: true, show_file_tree: false, open_enabled: true, open_port: 10001,
            tool_commands: "[]".into(), build_command: None, build_timeout_secs: None,
            boot_enabled: false, boot_order: 0,
            boot_check: String::new(), boot_required: false, boot_credential_mode: "s4u".into(),
            health_check: None,
            health_required: None,
            crash_restart: None,
        };
        let err = write_service_update(&db, &update_b2, "C:/p", "[]")
            .expect_err("更新到与他人相同的端口必须被拒绝");
        assert!(err.contains("已被本项目服务「svc-a」使用"), "错误要点名冲突服务: {}", err);
        update_b2.open_port = 10002;
        assert!(write_service_update(&db, &update_b2, "C:/p", "[]").is_ok(), "改回自己的端口应成功");

        // 关闭「打开」开关时不参与唯一性检查
        let mut c = add_params("svc-c", "C:/p");
        c.open_enabled = Some(false);
        c.open_port = Some(10001);
        assert!(insert_service_row(&db, &c, "C:/p", "[]").is_ok(), "未启用打开按钮时端口只是展示值");
    }

    #[test]
    fn test_insert_service_assigns_increasing_sort_index_and_defaults() {
        let db = test_db();
        let a = insert_service_row(&db, &add_params("a", "C:/p"), "C:/p", "[]").unwrap();
        let b = insert_service_row(&db, &add_params("b", "C:/p"), "C:/p", "[]").unwrap();
        assert_eq!(a.sort_index, 0);
        assert_eq!(b.sort_index, 1, "新增服务应排在末尾（MAX(sort_index)+1）");
        // 监听路径缺省跟随工作目录（JSON 数组形式，供前端直接 parse）
        assert_eq!(a.watch_paths, r#"["C:/p"]"#);
        assert!(a.enabled, "新建服务默认启用");
        assert!(!a.show_file_tree);
        assert!(a.crash_restart, "崩溃自动重启默认开启（与开关上线前的行为一致）");
        assert_eq!(a.boot_credential_mode, "s4u", "不开机启动时模式默认 s4u");
        // 项目不存在时拒绝
        let mut p = add_params("c", "C:/p");
        p.project_id = "nope".into();
        assert!(insert_service_row(&db, &p, "C:/p", "[]").is_err());
    }

    #[test]
    fn test_update_service_follows_cwd_and_rejects_missing() {
        let db = test_db();
        let svc = insert_service_row(&db, &add_params("a", "C:/p"), "C:/p", "[]").unwrap();

        let params = UpdateServiceParams {
            id: svc.id.clone(),
            name: "a2".into(),
            command: "npm start".into(),
            cwd: "C:/p/sub".into(),
            // 仍等于"旧 cwd 拼接值" → 应跟随新 cwd
            watch_paths: r#"["C:/p"]"#.into(),
            watch_include: "*".into(),
            watch_exclude: "".into(),
            env_vars: "K=V".into(),
            restart_mode: 2,
            enabled: false,
            show_file_tree: true,
            open_enabled: false,
            open_port: 0,
            tool_commands: "[]".into(),
            build_command: None,
            build_timeout_secs: None,
            boot_enabled: false,
            boot_order: 0,
            boot_check: String::new(),
            boot_required: false,
            boot_credential_mode: "password".into(),
            health_check: None,
            health_required: None,
            crash_restart: None,
        };
        let project_id = write_service_update(&db, &params, "C:/p/sub", "[]").unwrap();
        assert_eq!(project_id, "p1", "应回传所属项目，供调用方刷新监听");
        let got = db.with_conn(|c| {
            Ok(c.query_row(
                "SELECT name, cwd, watch_paths, enabled, show_file_tree, boot_credential_mode \
                 FROM services WHERE id=?1",
                [&svc.id],
                |r| Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i32>(3)?,
                    r.get::<_, i32>(4)?,
                    r.get::<_, String>(5)?,
                )),
            ).unwrap())
        }).unwrap();
        assert_eq!(got.0, "a2");
        assert_eq!(got.1, "C:/p/sub");
        assert_eq!(got.2, r#"["C:/p/sub"]"#, "监听路径处于跟随状态时应随 cwd 更新");
        assert_eq!(got.3, 0, "enabled=false 应写 0");
        assert_eq!(got.4, 1, "show_file_tree=true 应写 1");
        assert_eq!(got.5, "password", "凭据模式应随更新落库");

        // 自定义监听路径不被 cwd 变化覆盖
        let params2 = UpdateServiceParams { watch_paths: r#"["C:/other"]"#.into(), cwd: "C:/p/x".into(), ..params };
        write_service_update(&db, &params2, "C:/p/x", "[]").unwrap();
        let wp: String = db.with_conn(|c| Ok(c.query_row("SELECT watch_paths FROM services WHERE id=?1", [&svc.id], |r| r.get(0)).unwrap())).unwrap();
        assert_eq!(wp, r#"["C:/other"]"#, "用户显式配置的监听路径不应被 cwd 覆盖");

        // 不存在的 id：报错而不是静默成功
        let missing = UpdateServiceParams { id: "nope".into(), ..params2 };
        assert!(write_service_update(&db, &missing, "C:/p", "[]").is_err());
    }

    #[test]
    fn test_write_service_order_only_touches_own_project() {
        let db = test_db();
        let a = insert_service_row(&db, &add_params("a", "C:/p"), "C:/p", "[]").unwrap();
        let b = insert_service_row(&db, &add_params("b", "C:/p"), "C:/p", "[]").unwrap();
        let c = insert_service_row(&db, &add_params("c", "C:/p"), "C:/p", "[]").unwrap();

        write_service_order(&db, "p1", &[c.id.clone(), a.id.clone(), b.id.clone()]).unwrap();
        let order = db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM services WHERE project_id='p1' ORDER BY sort_index").unwrap();
            let ids: Vec<String> = stmt.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
            Ok(ids)
        }).unwrap();
        assert_eq!(order, vec![c.id.clone(), a.id.clone(), b.id.clone()]);

        // 含别的项目的 id：整条被忽略（不写、不报错），下标按"实际写入条数"连续编号，
        // 因此 b 会落到 0（而不是被外来 id 顶到 1）
        write_service_order(&db, "p1", &["other-project-svc".into(), b.id.clone()]).unwrap();
        let order2 = db.with_conn(|conn| {
            Ok(conn.query_row("SELECT id FROM services WHERE sort_index=0 AND project_id='p1'", [], |r| r.get::<_, String>(0)).unwrap())
        }).unwrap();
        assert_eq!(order2, b.id, "外来 id 不参与排序，本项目服务按下标连续重排");
        let untouched: String = db.with_conn(|conn| {
            Ok(conn.query_row("SELECT watch_paths FROM services WHERE id=?1", [&c.id], |r| r.get(0)).unwrap())
        }).unwrap();
        assert_eq!(untouched, r#"["C:/p"]"#, "未出现在列表中的服务不被改动");
    }

    // ── 三类校验（ARCH-26：此前只写在命令体里，零覆盖）──────────────

    /// 校验夹具：一个"已登记的项目目录"（DB 的 `projects.path` 就是白名单根的来源）、
    /// 它下面的一个子目录、以及一个**存在但没登记**的目录。三者都是真实目录。
    ///
    /// 目录名带 uuid：用例是并行跑的，共用同一个根的话谁先 `remove_dir_all`
    /// 就会把别人正在用的目录删掉（症状是一类莫名的"访问被拒绝"）。
    fn scope_fixture() -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("nexus_ut_svc_{}", uuid::Uuid::new_v4()));
        let project = base.join("proj");
        let sub = project.join("sub");
        let outside = base.join("outside");
        std::fs::create_dir_all(&sub).expect("建项目子目录");
        std::fs::create_dir_all(&outside).expect("建项目外目录");
        (project, sub, outside)
    }

    /// 把 `project` 登记进库里（历史配置视为已授权），返回可用的 DB
    fn db_with_project(project: &std::path::Path) -> Database {
        let db = test_db();
        db.with_conn(|c| {
            c.execute(
                "UPDATE projects SET path=?1 WHERE id='p1'",
                [project.to_string_lossy().replace('\\', "/")],
            ).map_err(|e| e.to_string())?;
            Ok(())
        }).expect("登记项目目录");
        db
    }

    /// cwd 收口：**允许项目外目录**（AI 添加服务时没有「选择目录」按钮，服务可以
    /// 不在项目目录里），但路径必须准确——真实存在的目录、非系统/敏感目录。
    #[test]
    fn test_validate_config_dirs_cwd_scope() {
        let (project, sub, outside) = scope_fixture();
        let db = db_with_project(&project);
        let paths = PathAllowlist::new();

        // 合法：落在已登记项目目录之下（老项目必须还能改配置）
        validate_config_dirs(&db, &paths, &sub.to_string_lossy(), "[]").expect("项目目录下的 cwd 应通过");

        // 合法：项目外的已存在目录（要求的是"路径准确"，不是"必须在项目内"）
        validate_config_dirs(&db, &paths, &outside.to_string_lossy(), "[]")
            .expect("项目外的已存在目录应通过");

        // 非法：目录不存在（路径写错不能被静默接受）
        let missing = project.join("does-not-exist");
        let err = validate_config_dirs(&db, &paths, &missing.to_string_lossy(), "[]")
            .expect_err("不存在的目录必须被拒");
        assert!(err.contains("不存在或不是目录"), "错误要说清原因: {}", err);

        // 非法：驱动器根（危险目录，防止一次 add_service 把白名单扩到整个盘）
        #[cfg(windows)]
        {
            let err = validate_config_dirs(&db, &paths, "C:\\", "[]")
                .expect_err("驱动器根必须被拒");
            assert!(err.contains("工作目录"), "错误要说清是哪一项: {}", err);
        }

        // 合法：cwd 留空 = 未配置（各命令自行决定是否允许为空，这里与旧行为一致）
        validate_config_dirs(&db, &paths, "", "[]").expect("空 cwd 应放行（由调用方决定是否允许）");

        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }

    /// 监听路径收口：合法 JSON + 项目内 → 通过；非法 JSON / 项目外目录 → 拒绝且说明原因。
    /// 它和白名单根是同一回事，还额外决定"改哪个目录的文件会弹重启"。
    #[test]
    fn test_validate_config_dirs_watch_paths_scope() {
        let (project, sub, outside) = scope_fixture();
        let db = db_with_project(&project);
        let paths = PathAllowlist::new();
        let cwd = project.to_string_lossy().to_string();
        let json = |p: &std::path::Path| serde_json::to_string(&vec![p.to_string_lossy().to_string()]).unwrap();

        // 合法：数组里的目录都在已登记范围内
        validate_config_dirs(&db, &paths, &cwd, &json(&sub)).expect("项目内的监听路径应通过");

        // 非法：不是 JSON 数组（前端传了半截/手改坏了）
        let err = validate_config_dirs(&db, &paths, &cwd, "[\"unclosed\"")
            .expect_err("非法 JSON 必须被拒");
        assert!(err.contains("监听路径") && err.contains("JSON"), "错误要能定位到字段与原因: {}", err);

        // 非法：项目外的已存在目录
        let err = validate_config_dirs(&db, &paths, &cwd, &json(&outside))
            .expect_err("项目外的监听路径必须被拒");
        assert!(err.contains("监听路径"), "错误要说清是哪一项: {}", err);

        // 合法：空 / `[]` = "跟随工作目录"（值由已校验的 cwd 派生），不因缺省值失败
        validate_config_dirs(&db, &paths, &cwd, "").expect("空串 = 跟随 cwd");
        validate_config_dirs(&db, &paths, &cwd, "[]").expect("[] = 跟随 cwd");
        validate_config_dirs(&db, &paths, &cwd, "  []  ").expect("带空白同样按跟随处理");

        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }

    /// 工具命令 JSON：合法通过；非法被拒且带上原始解析错误（缺哪个字段/哪个位置）。
    /// 这是前端直接提交的自由文本，校验只在保存入口，运行时再炸就只剩"面板空转"。
    #[test]
    fn test_validate_tool_commands_json() {
        // 合法：完整字段 / 显式超时 / 空数组 / 空串
        validate_tool_commands(r#"[{"id":"t1","name":"构建","command":"npm run build"}]"#)
            .expect("合法 JSON 应通过");
        validate_tool_commands(r#"[{"id":"t1","name":"构建","command":"npm run build","timeout_secs":0}]"#)
            .expect("显式超时应通过");
        validate_tool_commands("[]").expect("空数组 = 没配工具命令");
        validate_tool_commands("   ").expect("空白 = 未配置");

        // 非法：语法错误
        let err = validate_tool_commands("[{").expect_err("语法错误必须被拒");
        assert!(err.contains("工具命令配置不是合法 JSON"), "错误要说清是哪个字段: {}", err);
        assert!(err.len() > "工具命令配置不是合法 JSON: ".len(), "要带上 serde 的原因: {}", err);

        // 非法：是合法 JSON 但形状不对（对象不是数组）
        let err = validate_tool_commands(r#"{"id":"t1"}"#).expect_err("形状不对必须被拒");
        assert!(err.contains("工具命令配置不是合法 JSON"), "{}", err);

        // 非法：缺必填字段（前端多加/改名了字段时的真实形状）
        let err = validate_tool_commands(r#"[{"id":"t1"}]"#).expect_err("缺字段必须被拒");
        assert!(err.contains("missing field"), "错误要指出缺哪个字段: {}", err);
    }

    #[test]
    fn test_delete_service_row_removes_only_target() {
        let db = test_db();
        let a = insert_service_row(&db, &add_params("a", "C:/p"), "C:/p", "[]").unwrap();
        let b = insert_service_row(&db, &add_params("b", "C:/p"), "C:/p", "[]").unwrap();
        delete_service_row(&db, &a.id).unwrap();
        let left = db.with_conn(|conn| {
            Ok(conn.query_row("SELECT COUNT(*) FROM services", [], |r| r.get::<_, i32>(0)).unwrap())
        }).unwrap();
        assert_eq!(left, 1);
        // 删除不存在的行：不报错（幂等，重复删除不应失败）
        delete_service_row(&db, &a.id).unwrap();
        delete_service_row(&db, &b.id).unwrap();
        let left2 = db.with_conn(|conn| {
            Ok(conn.query_row("SELECT COUNT(*) FROM services", [], |r| r.get::<_, i32>(0)).unwrap())
        }).unwrap();
        assert_eq!(left2, 0);
    }

    /// 从模板添加服务：模板里的「打开」配置与崩溃自动重启开关必须一起复制
    /// （返回结构 + 落库值都要对）。后者是用户明确要求模板库可配置的字段，
    /// 漏复制会让"另存为模板 → 从模板添加"把关闭状态静默重置回开启。
    #[test]
    fn test_add_service_from_template_copies_open_config() {
        let db = test_db();
        let root = std::env::temp_dir().join(format!("nexus_ut_tpl_open_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = PathAllowlist::new();
        paths.set_project_root(Some(root.to_string_lossy().to_string())).unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO service_templates (id, name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, sort_index, tool_commands, open_tool_id, crash_restart)
                 VALUES ('t1','tpl','npm run dev',?1,'[]','*','','',0,1,0,1,3000,0,'[]','',0)",
                [root.to_string_lossy().to_string()],
            ).map_err(|e| e.to_string())?;
            Ok(())
        }).unwrap();

        let svc = add_service_from_template_impl(&db, &paths, "p1", "t1").expect("从模板添加服务");
        assert!(svc.open_enabled, "模板的打开开关应复制给新服务");
        assert_eq!(svc.open_port, 3000, "模板的指定端口应复制给新服务");
        assert!(!svc.crash_restart, "模板关闭的崩溃自动重启必须复制给新服务");

        db.with_conn(|conn| {
            let (oe, op, cr): (i32, i32, i32) = conn.query_row(
                "SELECT open_enabled, open_port, crash_restart FROM services WHERE id=?1",
                [&svc.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).map_err(|e| e.to_string())?;
            assert_eq!((oe, op, cr), (1, 3000, 0), "落库值也要与返回结构一致");
            Ok(())
        }).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 「另存为模板」必须把服务的崩溃自动重启开关一起写进模板。
    ///
    /// 与上一条合起来钉住完整往返：服务 → 模板 → 新服务。少了任一半，用户关掉的
    /// 开关都会在模板环节被静默重置回默认值。
    #[test]
    fn test_save_service_as_template_copies_crash_restart() {
        let db = test_db();
        let mut p = add_params("a", "C:/p");
        p.crash_restart = Some(false);
        let svc = insert_service_row(&db, &p, "C:/p", "[]").expect("插入服务");
        assert!(!svc.crash_restart);

        let tpl = save_service_as_template_impl(&db, &svc.id).expect("另存为模板");
        assert!(!tpl.crash_restart, "服务关闭的开关应写进模板");
        let stored: i32 = db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT crash_restart FROM service_templates WHERE id=?1",
                [&tpl.id], |r| r.get(0),
            ).unwrap())
        }).unwrap();
        assert_eq!(stored, 0, "落库值也要与返回结构一致");
    }
}
