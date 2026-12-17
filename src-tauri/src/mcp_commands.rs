//! MCP 的通用命令桥：把 Nexus 的用户级功能暴露给 AI。
//!
//! 为什么不是给每个命令手写一个 MCP 工具：Nexus 有六七十个用户命令，逐个写
//! schema 会把工具列表撑爆，而且加一个功能就要记得改两处。这里收成两个工具：
//! - `nexus_commands`：返回命令目录（名称、说明、参数、是否不可逆）；
//! - `nexus_invoke`：按名称执行，参数用与前端一致的 camelCase。
//!
//! **不在这里的东西**：文件读写/搜索（dsh 自己的文件工具已覆盖，且更顺手）、
//! 原生文件对话框（需要人手操作）、AI 会话自身的启停/升级（递归且会杀掉调用它的
//! 会话）、窗口/内部事件（不是用户功能）。这些要么没有意义，要么会把宿主弄坏。

use std::collections::HashMap;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::AppState;

/// AI 改完数据后广播给界面的统一事件（`nexus-data-changed`）。
///
/// 为什么必须有：AI 走的是后端命令，前端的服务列表/项目列表都是 React 状态；
/// 不通知的话，卡片要等用户切项目（组件重挂载）才出现。
/// 只广播"哪个域变了"，由界面自己决定刷新哪一块，避免每次 AI 操作都全量重载。
#[derive(Clone, Serialize)]
pub struct NexusDataChanged {
    pub kind: String,
    /// 服务类变更所属项目（前端据此只刷新相关项目；None = 全局域）
    pub project_id: Option<String>,
    /// 具体变更的服务 id：界面据此提示"AI 改了正在编辑的服务"（列表刷新不需要它）
    pub changed_ids: Vec<String>,
}

/// 广播数据变更（语义工具也可以复用，见 `mcp.rs` 的 update_service）。
pub fn emit_changed(
    app: &AppHandle,
    kind: &str,
    project_id: Option<String>,
    changed_ids: Vec<String>,
) {
    if let Err(e) = app.emit(
        "nexus-data-changed",
        NexusDataChanged {
            kind: kind.to_string(),
            project_id,
            changed_ids,
        },
    ) {
        log::warn!("[mcp] 广播数据变更失败（kind={}）: {}", kind, e);
    }
}

/// 不可逆命令：必须显式传 `confirm: true` 才执行。
///
/// 不是"弹窗确认"（用户已经明确不要了），而是给调用方一个必须写出来的意图声明：
/// 模型误把 `delete_project` 当成 `get_project` 时不会顺手删掉数据。
const DESTRUCTIVE: &[&str] = &[
    "delete_project",
    "delete_service",
    "delete_service_template",
    "delete_open_tool",
    "uninstall_node_version",
    "uninstall_boot_runner",
];

/// 命令目录（供模型发现能力）。参数用示例值表达类型，避免维护一份完整 JSON Schema。
pub fn catalog() -> Value {
    let entries = vec![
        // ── 项目 ──────────────────────────────────────────────
        c("get_projects", "列出全部项目（id/名称/路径/收藏/排序）", json!({}), false),
        c("get_project_detail", "项目详情（项目 + 全部服务；不含模板）。服务里含环境变量值，不要把密钥回显到回复/日志", json!({ "projectId": "string" }), false),
        c("add_project", "新建项目。名称唯一；path 必须是已存在的目录且作为工作区根", json!({ "name": "string", "path": "string" }), false),
        c("update_project", "修改项目名称/路径。path 必须存在；只改项目记录，不移动文件，也不会自动改服务的 cwd/watch_paths——改路径后要逐个检查服务", json!({ "id": "string", "name": "string", "path": "string" }), false),
        c("delete_project", "删除项目及其服务记录（先停进程；不删文件；不可逆）", json!({ "id": "string", "confirm": true }), true),
        c("duplicate_project", "复制项目：同一 path 下复制全部服务和打开工具绑定，名称加 _copy；用于同仓库多套配置", json!({ "id": "string" }), false),
        c("toggle_pin_project", "切换项目收藏（只影响排序）", json!({ "id": "string" }), false),
        // ── 服务 ──────────────────────────────────────────────
        c("get_services", "列出项目下的服务（含完整字段与环境变量值；不要把密钥回显到回复/日志；修改优先用语义 update_service）", json!({ "projectId": "string" }), false),
        c("add_service", "直接新建服务（不再需要用户保存面板）。用户要求启动但服务不在列表时用它把服务纳入 Nexus 管理，创建后再 start_service；不要用终端直接跑。所有开关都要按项目实际情况判断，不要照抄默认值：restartMode 和 showFileTree 必填——代码会被 AI 修改且需要重启的服务传 restartMode=3、showFileTree=true，中间件/基础设施/构建脚本传 restartMode=0、showFileTree=false；cwd 必填且必须是服务实际所在目录，判定规则（通用）：从启动命令引用的相对路径/脚本/模块反推必需目录；父级若有工作区/多模块配置（workspaces、多模块构建文件、go.work）或启动脚本/README 表明应从上层启动或构建，则取上层；最终取能让启动命令、相对路径与构建产物成立的**最小自洽目录**——不能用项目根/上级目录顶替，也不能用缺少运行所需配置的子目录顶替；不确定时先读 README/启动脚本/构建配置或实际启动验证一次，最后才问用户；openEnabled 只有浏览器可访问的前端/门户才传 true，后端 API/中间件保持 false（省略=false），openPort 0=自动；编译型/产物型服务（启动命令直接跑 jar/dist/exe）应把构建写进 buildCommand（重启时先停服务再构建、成功才启动；启动/开机/崩溃恢复不构建），启动命令只写纯启动；开发服务器（npm run dev）不需要 buildCommand；toolCommands 省略时会读取服务工作目录的真实项目配置自动预填（package.json 实际 scripts / pom.xml / build.gradle / go.mod 等），无需手填，有特殊命令再显式传；创建后必须立即 start_service（或 start_project）并 wait_for_ready + 读日志验证运行，不要添加完就结束；验证失败且日志显示依赖缺失时按依赖流程处理：先查重（已登记/已运行/外部提供的依赖不重复添加），缺失且本机可管理的依赖先向用户说明并征得同意再 add_service，配好 health_check 并排在依赖方之前", json!({
            "projectId": "string", "name": "string", "command": "string", "cwd": "string(服务根绝对路径：以启动命令/相对路径/构建产物实际依赖的最小自洽目录为准；不是项目根/上级目录，也不是缺运行配置的子目录)",
            "watchPaths": "string(JSON数组)", "envVars": "string(dotenv或JSON)",
            "restartMode": 3, "toolCommands": "string?(省略/空=按工作目录实际项目配置自动预填)",
            "buildCommand": "string?(重启前构建命令；空=不构建)", "buildTimeoutSecs": 600,
            "watchInclude": "string?", "watchExclude": "string?", "enabled": "bool?",
            "showFileTree": true, "openEnabled": false, "openPort": 0,
            "bootEnabled": "bool?", "bootOrder": 0, "bootCheck": "string?",
            "bootRequired": "bool?", "bootCredentialMode": "s4u?",
            "healthCheck": "string?", "healthRequired": true, "crashRestart": true
        }), false),
        c("update_service", "更新服务配置（全量字段；healthCheck/crashRestart/buildCommand/buildTimeoutSecs 省略时保持原值；restartMode 0=关闭/1=确认重启/2=自动重启/3=仅 AI 修改后重启；openEnabled/openPort 控制浏览器打开；buildCommand 是重启前构建命令：重启时先停服务再构建、成功才启动，启动/开机/崩溃恢复不执行）", json!({
            "id": "string", "name": "string", "command": "string", "cwd": "string",
            "watchPaths": "string", "watchInclude": "string", "watchExclude": "string",
            "envVars": "string", "restartMode": 0, "enabled": true, "showFileTree": false,
            "toolCommands": "string", "openEnabled": false, "openPort": 0,
            "buildCommand": "string?(省略=保持原值；空=不构建)", "buildTimeoutSecs": "number?",
            "bootEnabled": false, "bootOrder": 0, "bootCheck": "",
            "bootRequired": false, "bootCredentialMode": "s4u",
            "healthCheck": "string", "healthRequired": true, "crashRestart": true
        }), false),
        c("delete_service", "删除服务（先停进程；只删 Nexus 记录，不删文件；不可逆）。优先用语义 delete_service（会弹用户确认）；测试/诊断临时添加的服务在测试完成后清理", json!({ "id": "string", "confirm": true }), true),
        c("reorder_services", "调整服务顺序（即 start_project 的启动顺序和界面顺序）", json!({ "projectId": "string", "orderedIds": ["string"] }), false),
        // ── 服务模板 ──────────────────────────────────────────
        c("get_service_templates", "列出服务模板（含环境变量值；不要把密钥回显到回复/日志）", json!({}), false),
        c("save_service_as_template", "把服务另存为模板", json!({ "serviceId": "string" }), false),
        c("add_service_from_template", "从模板添加服务。按当前项目实际情况重新判断，不要直接沿用模板：可选 restartMode/showFileTree/openEnabled/openPort，显式传了就覆盖模板值（代码服务常传 restartMode=3、showFileTree=true；后端/中间件不要因为模板开了浏览器打开就保留，传 openEnabled=false、showFileTree=false）；省略 = 沿用模板。模板里的重启前构建命令会一并复制；需要改就添加后用 update_service 改 buildCommand", json!({
            "projectId": "string", "templateId": "string",
            "restartMode": "number?", "showFileTree": "bool?",
            "openEnabled": "bool?", "openPort": "number?"
        }), false),
        c("create_service_template", "新建模板（重启前构建命令随模板保存，从模板添加服务时一并复制）", json!({
            "name": "string", "command": "string", "cwd": "string",
            "watchPaths": "string", "watchInclude": "*", "watchExclude": "",
            "envVars": "", "restartMode": 0, "enabled": true, "showFileTree": false,
            "openEnabled": false, "openPort": 0, "toolCommands": "[]", "openToolId": "",
            "buildCommand": "string?(重启前构建命令；空=不构建)", "buildTimeoutSecs": 600,
            "crashRestart": true
        }), false),
        c("update_service_template", "修改模板（buildCommand/buildTimeoutSecs 省略时保持原值）", json!({
            "id": "string", "name": "string", "command": "string", "cwd": "string",
            "watchPaths": "string", "watchInclude": "string", "watchExclude": "string",
            "envVars": "string", "restartMode": 0, "enabled": true, "showFileTree": false,
            "openEnabled": false, "openPort": 0, "toolCommands": "string", "openToolId": "",
            "buildCommand": "string?(省略=保持原值；空=不构建)", "buildTimeoutSecs": "number?",
            "crashRestart": true
        }), false),
        c("delete_service_template", "删除模板（不可逆）", json!({ "id": "string", "confirm": true }), true),
        c("reorder_service_templates", "调整模板顺序", json!({ "orderedIds": ["string"] }), false),
        c("export_service_templates", "导出模板到文件", json!({ "path": "string", "ids": ["string"] }), false),
        c("import_service_templates", "从文件导入模板", json!({ "path": "string" }), false),
        // ── 进程 ──────────────────────────────────────────────
        c("start_service", "启动单个服务（不执行重启前构建命令；需要先构建用 restart_service）。先检查端口占用；1/2 模式启动后挂文件监听（3 模式不挂）。启动后必须 wait_for_ready 并读日志；项目还有其他已启用未运行服务时，如果用户要的是整个项目请改用 start_project。服务不在列表时先通过 add_service 创建，不要用终端直接跑", json!({ "serviceId": "string" }), false),
        c("stop_service", "停止单个服务（含进程树）", json!({ "serviceId": "string" }), false),
        c("restart_service", "重启单个服务（配置了重启前构建命令时：先停 → 构建 → 成功才启动；否则先停再启动。3 模式也适用）", json!({ "serviceId": "string" }), false),
        c("start_project_services", "启动项目全部已启用服务（不执行各服务的重启前构建命令；需要先构建请逐个 restart_service），按 sort_index 顺序；配了 health_check 且 health_required=true（默认）时会等它就绪再起后面的服务，health_required=false 不等（用于无依赖服务并行启动）；端口冲突跳过；1/2 模式挂监听，3 模式不挂。未启用的不会启动（语义工具会回 not_enabled）；启动后必须 wait_for_ready 并检查 failed/failed_logs。应有服务不在列表时先通过 add_service 创建，不要用终端直接跑", json!({ "projectId": "string" }), false),
        c("stop_project_services", "停止项目全部服务（含进程树与监听）。正在进行的「全部启动」也会被取消：后面排队未启动的服务不再拉起", json!({ "projectId": "string" }), false),
        c("get_running", "当前运行/失败状态（含监听端口与失败日志）", json!({}), false),
        c("get_service_logs", "读取服务日志快照（启动后用它检查连接拒绝/端口/找不到依赖等错误）", json!({ "serviceKey": "string" }), false),
        c("run_tool_command", "执行服务配置里的工具命令（只跑已配置的构建/清理/安装等命令，不用于启动临时服务）。runId 每次唯一（如 uuid）；会阻塞到命令结束并返回输出/退出码；长任务注意 MCP 客户端超时", json!({
            "serviceId": "string", "commandId": "string", "runId": "string"
        }), false),
        c("stop_tool_command", "停止正在运行的工具命令（用 run_tool_command 的 runId）", json!({ "runId": "string" }), false),
        c("unfollow_service_log", "取消跟随服务日志文件", json!({ "serviceId": "string" }), false),
        c("start_watching", "启动文件监听（serviceId 省略 = 整个项目；只监听 restart_mode 为 1/2 的服务，3=仅 AI 修改后重启不挂监听）", json!({
            "projectId": "string", "serviceId": "string?"
        }), false),
        c("stop_watching", "停止文件监听（serviceId 省略 = 整个项目）", json!({
            "projectId": "string", "serviceId": "string?"
        }), false),
        // ── Node ──────────────────────────────────────────────
        c("get_node_runtime", "当前 Node 运行时状态", json!({}), false),
        c("list_node_versions", "已安装/可安装的 Node 版本", json!({}), false),
        c("set_nvm_mirrors", "设置 Node/npm 镜像", json!({ "nodeMirror": "string", "npmMirror": "string" }), false),
        c("install_node_version", "安装 Node 版本（可能耗时数分钟）", json!({ "version": "string" }), false),
        c("uninstall_node_version", "卸载 Node 版本（不可逆）", json!({ "version": "string", "confirm": true }), true),
        c("use_node_version", "切换当前 Node 版本（全局）", json!({ "version": "string" }), false),
        c("download_nvm_installer", "下载 nvm 安装器", json!({}), false),
        c("run_nvm_installer", "运行 nvm 安装器（系统级）", json!({}), false),
        // ── 打开工具 ──────────────────────────────────────────
        c("list_open_tools", "列出外部打开工具", json!({}), false),
        c("detect_and_add_open_tools", "自动检测本机工具并添加", json!({ "scanDir": "string?" }), false),
        c("save_open_tool", "新增/修改外部打开工具", json!({
            "id": "string?", "name": "string", "executable": "string", "args": "string"
        }), false),
        c("delete_open_tool", "删除外部打开工具（不可逆）", json!({ "id": "string", "confirm": true }), true),
        c("get_open_tool_usage", "查询工具被哪些模板引用", json!({ "id": "string" }), false),
        c("set_service_open_tool", "给服务绑定打开工具（toolId 省略 = 解绑）", json!({
            "serviceId": "string", "toolId": "string?"
        }), false),
        c("list_service_open_tool_bindings", "列出项目内服务与打开工具的绑定", json!({ "projectId": "string" }), false),
        c("open_service_with_tool", "用绑定的工具打开服务目录", json!({ "serviceId": "string" }), false),
        // ── 开机启动 ──────────────────────────────────────────
        c("get_boot_runner_status", "开机启动器状态", json!({}), false),
        c("get_boot_services_status", "开机启动服务状态", json!({}), false),
        c("install_boot_runner", "安装/修复开机启动器（mode: s4u|password，系统级）", json!({ "mode": "s4u" }), false),
        c("uninstall_boot_runner", "卸载开机启动器（不可逆）", json!({ "mode": "s4u", "confirm": true }), true),
        c("start_boot_runner", "启动开机启动器", json!({ "mode": "s4u" }), false),
        c("stop_boot_runner", "停止开机启动器", json!({ "mode": "s4u" }), false),
        c("set_service_boot_enabled", "设置服务是否开机启动", json!({ "serviceId": "string", "enabled": true }), false),
        c("get_autostart_enabled", "Nexus 是否随登录自启", json!({}), false),
        c("set_autostart_enabled", "设置 Nexus 随登录自启（系统级）", json!({ "enabled": true }), false),
        // ── 查看/打开（Nexus 专属的归档查看） ─────────────────
        c("open_terminal", "在指定目录打开终端", json!({ "path": "string" }), false),
        c("open_in_explorer", "在资源管理器中打开", json!({ "path": "string" }), false),
        c("open_path_with_default_app", "用系统默认程序打开", json!({ "path": "string" }), false),
        c("read_class_file", "读取 .class 字节码视图", json!({ "path": "string" }), false),
        c("decompile_class", "反编译 .class", json!({ "path": "string" }), false),
        c("list_jar", "列出 jar 条目", json!({ "path": "string", "nested": ["string"] }), false),
        c("read_jar_entry", "读取 jar 条目", json!({ "path": "string", "nested": ["string"], "name": "string" }), false),
        // ── 布局 / 应用信息 ──────────────────────────────────
        c("get_app_version", "Nexus 版本号", json!({}), false),
        c("get_app_paths", "数据/日志目录", json!({}), false),
        c("open_app_dir", "打开数据/日志目录（kind: data|logs）", json!({ "kind": "data" }), false),
        c("save_layout", "保存布局键值", json!({ "items": { "key": "value" } }), false),
        c("load_layout", "读取全部布局键值", json!({}), false),
        c("reset_layout", "恢复默认布局", json!({}), false),
    ];
    json!({ "ok": true, "commands": entries })
}

fn c(name: &str, description: &str, params: Value, destructive: bool) -> Value {
    json!({
        "name": name,
        "description": description,
        "params": params,
        "destructive": destructive,
    })
}

/// 需要在 Nexus 界面由用户点「允许一次」的命令。
///
/// 判据 =「能执行代码 / 能改系统级持久化或全局工具链」。注意与 `DESTRUCTIVE` 的区别：
/// `confirm: true` 是**给模型写的意图声明**——模型照写不误，它不是人点的；这里的命令
/// 必须过人（项目文件/日志里的一段提示注入就足以让模型替用户按下按钮）。
const NEEDS_USER_CONFIRM: &[&str] = &[
    "add_service",
    // 从模板建服务同样是"写一条将被执行的命令"：模板可能刚被 AI 导入/修改过
    // （import/update_service_template 不弹窗），不能成为绕过 add_service 闸门的后门
    "add_service_from_template",
    "update_service",
    // 删除不可逆，且会停进程：语义 delete_service 已单独弹确认，这里兜住通用桥的入口
    "delete_service",
    "delete_project",
    "save_open_tool",
    "open_service_with_tool",
    "run_tool_command",
    "open_path_with_default_app",
    "install_boot_runner",
    "start_boot_runner",
    "stop_boot_runner",
    "set_service_boot_enabled",
    "set_autostart_enabled",
    "install_node_version",
    "use_node_version",
    "set_nvm_mirrors",
    "run_nvm_installer",
    // 2026-12-15 审计：这些不可逆 / 全局工具链操作原先只有模型可写的 confirm:true，
    // 被提示注入的 AI 可无弹窗卸载 Node/开机启动器、删模板/打开工具。
    "uninstall_node_version",
    "uninstall_boot_runner",
    "delete_service_template",
    "delete_open_tool",
    // 导出会覆盖白名单内已存在的文件（可跨项目），需要用户看过目标路径再允许
    "export_service_templates",
];

/// MCP 桥允许写进布局表的键：**白名单**，只放行「面板几何 / 字号」这类无安全含义的键。
///
/// 2026-12-15 审计：旧实现只黑名单 `mcp_confirm`，于是 AI 可以无确认改 `npm_registry`
/// （之后安装/升级 AI 运行时执行攻击者 npm 包）、伪造 `dsh_update_*` 更新提示、改
/// `close_to_tray` / `selected_project_id` 等行为偏好。安全与行为设置只能由用户在设置界面改。
const MCP_WRITABLE_LAYOUT_KEYS: &[&str] = &[
    "left_panel_width",
    "left_panel_collapsed",
    "service_panel_collapsed",
    "right_panel_top_height",
    "ai_panel_width",
    "editor_font_size",
];

fn mcp_writable_layout_key(key: &str) -> bool {
    MCP_WRITABLE_LAYOUT_KEYS.contains(&key)
}

/// 项目/服务域命令的「目标项目」；`None` = 全局域命令（不参与绑定项目校验）。
///
/// 语义工具（list_services/start_service…）早就用 `BoundProject` 收死了范围；
/// 通用桥必须作同一套判定，否则 `nexus_invoke` 就是绕过它的后门。
fn target_project_id(
    command: &str,
    params: &Value,
    service_owner_of: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    let need = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("缺少字符串参数 {}", key))
    };
    let service_owner = |key: &str| -> Result<String, String> {
        let id = need(key)?;
        service_owner_of(&id).ok_or_else(|| format!("找不到服务: {}", id))
    };
    Ok(match command {
        // 参数里直接带 projectId
        "get_project_detail"
        | "get_services"
        | "add_service"
        | "reorder_services"
        | "add_service_from_template"
        | "start_project_services"
        | "stop_project_services"
        | "start_watching"
        | "stop_watching"
        | "list_service_open_tool_bindings" => Some(need("projectId")?),
        // 项目 id 在 `id` 里
        "update_project" | "delete_project" | "duplicate_project" | "toggle_pin_project" => {
            Some(need("id")?)
        }
        // 服务域：按服务 id 反查所属项目
        "update_service" | "delete_service" => Some(service_owner("id")?),
        "save_service_as_template"
        | "start_service"
        | "stop_service"
        | "restart_service"
        | "run_tool_command"
        | "unfollow_service_log"
        | "set_service_open_tool"
        | "open_service_with_tool" => Some(service_owner("serviceId")?),
        "get_service_logs" => Some(service_owner("serviceKey")?),
        _ => None,
    })
}

/// 文件类 MCP 命令的边界：路径必须落在绑定项目目录或其服务 cwd 内。
///
/// 2026-12-15 审计：`read_class_file` / `decompile_class` / `list_jar` / `read_jar_entry`
/// 等走的是全局文件白名单（所有项目 + 服务 cwd 的并集），于是绑定项目 A 的 AI 只要
/// 列出项目 B 的路径就能读 B 的 jar/class 资源。这里把这类命令收回到当前项目。
fn check_file_command_scope(
    state: &AppState,
    command: &str,
    params: &Value,
    bound_project: Option<&str>,
) -> Result<(), String> {
    const FILE_COMMANDS: &[&str] = &[
        "read_class_file",
        "decompile_class",
        "list_jar",
        "read_jar_entry",
        "open_terminal",
        "open_in_explorer",
        "open_path_with_default_app",
    ];
    if !FILE_COMMANDS.contains(&command) {
        return Ok(());
    }
    let Some(raw) = params.get("path").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(bound) = bound_project else {
        return Err(
            "当前 AI 会话没有绑定项目，文件类命令不可用（请在 Nexus 里选中项目后重开 AI 面板）"
                .into(),
        );
    };
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    let project_path: Option<String> = crate::database::projects::project_path(&state.db, bound);
    if let Some(p) = project_path {
        if let Ok(c) = std::fs::canonicalize(p.trim()) {
            roots.push(c);
        }
    }
    let cwds: Vec<String> =
        crate::database::services::service_cwds_for_project(&state.db, bound);
    for c in cwds {
        if let Ok(c) = std::fs::canonicalize(c.trim()) {
            roots.push(c);
        }
    }
    match std::fs::canonicalize(raw) {
        Ok(canon) => {
            if roots.iter().any(|root| canon.starts_with(root)) {
                Ok(())
            } else {
                Err(format!(
                    "权限边界：路径不在当前绑定项目（{bound}）的目录内，已拒绝：{raw}"
                ))
            }
        }
        // 路径不存在/不可解析：交给下游命令给出具体错误
        Err(_) => Ok(()),
    }
}

/// 服务配置里除 command/cwd 之外、同样能提权或持久化的字段。
///
/// 确认框如果只显示主命令，用户就不知道这一次还顺带写入了"工具命令"（之后可由
/// run_tool_command 执行）或"开机启动"（提权持久化）——这些不是同一件事，必须说出来。
fn extra_risk_notes(params: &Value) -> String {
    let mut out = String::new();
    // 环境变量只列**键名**（值可能是密钥）：只报「N 项」会让用户批准自己没看到的内容——
    // 例如 NODE_OPTIONS=--require C:\proj\evil.js 能让一条看似无害的 npm start 执行任意代码。
    if let Some(env) = params.get("envVars").and_then(Value::as_str) {
        let keys = env_var_keys(env);
        if !keys.is_empty() {
            out.push_str(&format!("\n环境变量键：{}（值不展开）", keys.join(", ")));
        }
    }
    if let Some(commands) = params.get("toolCommands").and_then(Value::as_str) {
        let commands = commands.trim();
        if !commands.is_empty() && commands != "[]" {
            let shown: String = commands.chars().take(300).collect();
            out.push_str(&format!("\n工具命令：{shown}"));
        }
    }
    if params.get("bootEnabled").and_then(Value::as_bool) == Some(true) {
        let mode = params
            .get("bootCredentialMode")
            .and_then(Value::as_str)
            .unwrap_or("s4u");
        out.push_str(&format!("\n开机启动：开（{mode}）"));
    }
    out
}

/// 从 dotenv 或 JSON 形式的环境变量文本里提取**键名**（值可能是密钥，确认框不展示）。
fn env_var_keys(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            return map.keys().cloned().collect();
        }
    }
    trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('=').map(|(k, _)| k.trim().to_string()))
        .filter(|k| !k.is_empty())
        .collect()
}

/// 弹窗文案：人话 + 关键参数。
///
/// **不展开环境变量值**（可能是密钥）：只报条数。命令本身要原样展示——用户是在
/// 批准"这条命令将被执行"，藏起来就等于没批准。
fn confirm_prompt(
    command: &str,
    params: &Value,
    template_of: impl Fn(&str) -> Option<(String, String, String, String, i64)>,
) -> (String, String) {
    let s = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or("");
    let env_count = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(|v| {
                v.lines()
                    .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                    .count()
            })
            .unwrap_or(0)
    };
    let bool_param = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_bool)
            .map(|b| b.to_string())
            .unwrap_or_else(|| "未指定".to_string())
    };
    let detail = match command {
        "add_service" => format!(
            "新建服务（服务启动时会执行下面这条命令）\n名称：{}\n命令：{}\n工作目录：{}\n环境变量：{} 项（值不展开）\n重启模式：{}\n构建命令：{}\n浏览器打开：{}{}",
            s("name"),
            s("command"),
            s("cwd"),
            env_count("envVars"),
            params.get("restartMode").and_then(Value::as_i64).map(restart_mode_label).unwrap_or("未指定（必须指定）"),
            build_command_text(params, "未配置"),
            open_setting_text(params, "未指定（默认关）"),
            extra_risk_notes(params)
        ),
        "update_service" => format!(
            "修改服务配置（服务下次启动时会执行新的命令）\n名称：{}\n命令：{}\n工作目录：{}\n环境变量：{} 项（值不展开）\n构建命令：{}{}",
            s("name"),
            s("command"),
            s("cwd"),
            env_count("envVars"),
            build_command_text(params, "保持不变（沿用原值）"),
            extra_risk_notes(params)
        ),
        "add_service_from_template" => {
            let template_id = s("templateId");
            match template_of(template_id) {
                Some((name, command, cwd, build_command, build_timeout_secs)) => {
                    let build = if build_command.trim().is_empty() {
                        "未配置".to_string()
                    } else {
                        let timeout = if build_timeout_secs == 0 {
                            "不限制".to_string()
                        } else {
                            format!("{} 秒", build_timeout_secs)
                        };
                        format!("{}（超时 {}）", build_command.trim(), timeout)
                    };
                    format!(
                        "从模板新建服务（启动时会执行模板里的命令）\n模板：{}\n命令：{}\n工作目录：{}\n构建命令：{}\n目标项目：{}\n重启模式：{}\n浏览器打开：{}",
                        name, command, cwd, build, s("projectId"),
                        params.get("restartMode").and_then(Value::as_i64).map(restart_mode_label).unwrap_or("沿用模板"),
                        open_setting_text(params, "沿用模板")
                    )
                }
                None => format!(
                    "从模板新建服务\n模板 id：{}\n目标项目：{}\n\n（读取模板内容失败；执行分支会再校验一次）",
                    template_id, s("projectId")
                ),
            }
        }
        "delete_service" => format!(
            "删除服务（不可逆）\n服务 id：{}\n\n会先停止它的运行实例，再删除 Nexus 记录；不删除文件。",
            s("id")
        ),
        "delete_project" => format!(
            "删除项目（不可逆）\n项目 id：{}\n\n会先停止项目服务，再删除 Nexus 记录；不删除文件。",
            s("id")
        ),
        "save_open_tool" => format!(
            "保存外部打开工具\n名称：{}\n可执行文件：{}\n参数：{}\n\n保存后，用该工具打开服务时会启动这个程序。",
            s("name"), s("executable"), s("args")
        ),
        "open_service_with_tool" => format!(
            "用外部工具打开服务目录\nserviceId：{}\n\n这会启动该服务绑定的外部程序。",
            s("serviceId")
        ),
        "run_tool_command" => format!(
            "执行服务配置里的工具命令\nserviceId：{}\ncommandId：{}\n\n命令内容来自该服务的工具命令配置。",
            s("serviceId"), s("commandId")
        ),
        "open_path_with_default_app" => format!(
            "用系统默认程序打开文件\n路径：{}\n\n如果该文件是可执行文件，这等于直接运行它。",
            s("path")
        ),
        "install_boot_runner" => format!(
            "安装/修复开机启动器（创建系统级计划任务）\nmode：{}",
            s("mode")
        ),
        "start_boot_runner" => format!("启动开机启动器\nmode：{}", s("mode")),
        "stop_boot_runner" => format!("停止开机启动器\nmode：{}", s("mode")),
        "set_service_boot_enabled" => format!(
            "修改服务的开机启动设置\nserviceId：{}\nenabled：{}",
            s("serviceId"),
            bool_param("enabled")
        ),
        "set_autostart_enabled" => {
            format!("修改 Nexus 是否随登录自启\nenabled：{}", bool_param("enabled"))
        }
        "install_node_version" => format!("安装 Node 版本：{}", s("version")),
        "use_node_version" => format!("切换全局 Node 版本：{}", s("version")),
        "set_nvm_mirrors" => format!(
            "修改 nvm 镜像（影响后续 Node 下载的来源）\nnode 镜像：{}\nnpm 镜像：{}",
            s("nodeMirror"),
            s("npmMirror")
        ),
        "run_nvm_installer" => "运行 nvm 安装器（会弹出系统级安装/UAC 窗口）".to_string(),
        "delete_service_template" => format!("删除服务模板（不可逆）\n模板 id：{}", s("id")),
        "delete_open_tool" => format!("删除外部打开工具（不可逆）\n工具 id：{}", s("id")),
        "uninstall_node_version" => format!("卸载 Node 版本：{}", s("version")),
        "uninstall_boot_runner" => format!("卸载开机启动器（不可逆）\nmode：{}", s("mode")),
        "export_service_templates" => format!(
            "导出服务模板到文件（会覆盖已存在的同名文件）\n路径：{}\n模板 id：{}",
            s("path"),
            params.get("ids").map(|v| v.to_string()).unwrap_or_else(|| "（全部）".into())
        ),
        _ => {
            let text: String = params.to_string().chars().take(800).collect();
            format!("参数：{}", text)
        }
    };
    (
        format!("AI 请求执行：{}", command),
        format!("{detail}\n\n这是 AI 通过 MCP 发起的操作。请确认内容可信后再允许。"),
    )
}

/// 读取 MCP 创建服务的重启策略；缺省 = None。
///
/// `add_service` 必须显式传（代码服务 3，中间件/基础设施 0）；模板创建省略 = 沿用模板。
/// 界面自己的新建服务不经过这里。
fn optional_restart_mode(params: &Value, command: &str) -> Result<Option<i32>, String> {
    match params.get("restartMode") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .filter(|m| (0..=3).contains(m))
            .map(|m| Some(m as i32))
            .ok_or_else(|| format!("{command} 的 restartMode 只能是 0/1/2/3")),
    }
}

/// 读取 MCP 创建服务的浏览器打开设置；缺省 = None（沿用模板 / 后端默认关闭）。
fn optional_open_settings(
    params: &Value,
    command: &str,
) -> Result<(Option<bool>, Option<i32>), String> {
    let enabled = match params.get("openEnabled") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| format!("{command} 的 openEnabled 必须是布尔值"))?,
        ),
    };
    let port = match params.get("openPort") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let p = v
                .as_i64()
                .ok_or_else(|| format!("{command} 的 openPort 必须是整数"))?;
            if !(0..=65535).contains(&p) {
                return Err(format!("{command} 的 openPort 必须在 0-65535 之间（0 = 自动）"));
            }
            Some(p as i32)
        }
    };
    Ok((enabled, port))
}

/// 读取 MCP 创建服务的目录树展示开关；缺省 = None。
///
/// `add_service` 必须显式传（源码型服务 true，中间件/基础设施 false）；
/// 模板创建省略 = 沿用模板。界面自己的新建服务不经过这里。
fn optional_show_file_tree(params: &Value, command: &str) -> Result<Option<bool>, String> {
    match params.get("showFileTree") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("{command} 的 showFileTree 必须是布尔值")),
    }
}

/// 读取 MCP 创建服务的工作目录；**add_service 必须显式给出**。
///
/// 后端对空 cwd 按"未配置"放行（服务此时起不来），而项目根/上级目录又总是合法目录——
/// 两者都不会报错，最终表现为"服务的工作目录不准"。所以在弹确认框之前先挡一次，
/// 让模型拿到可修正的错误，而不是建出一条目录不对的服务。
fn required_add_service_cwd(params: &Value) -> Result<String, String> {
    params
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            "add_service 必须传 cwd：服务实际所在目录（服务根）——以启动命令、相对路径与\
             构建产物依赖的最小自洽目录为准；不能用项目根/上级目录代替，\
             也不要用缺少运行配置的子目录代替，不能留空"
                .to_string()
        })
}

fn restart_mode_label(mode: i64) -> &'static str {
    match mode {
        0 => "0（关闭监听）",
        1 => "1（确认重启）",
        2 => "2（自动重启）",
        3 => "3（仅 AI 修改后重启）",
        _ => "无效值",
    }
}

/// 确认框里的重启前构建命令（这是会被自动执行的一段命令，必须让用户看到原文）。
///
/// `inherit_if_absent`：字段没传时显示什么——新建服务是"未配置"，增量更新是"保持不变"
/// （update_service 省略字段 = 沿用原值，显示"未配置"会误导用户）。
fn build_command_text(params: &Value, inherit_if_absent: &str) -> String {
    if params.get("buildCommand").is_none() {
        return inherit_if_absent.to_string();
    }
    let Some(cmd) = params.get("buildCommand").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return "未配置".to_string();
    };
    let shown: String = cmd.chars().take(600).collect();
    let timeout = params.get("buildTimeoutSecs").and_then(Value::as_i64)
        .map(|t| if t == 0 { "不限制".to_string() } else { format!("{} 秒", t) })
        .unwrap_or_else(|| "默认".to_string());
    format!("{}（超时 {}）", shown, timeout)
}

/// 确认框里的浏览器打开设置；省略时按调用方给的口径（新建默认关 / 模板沿用）。
fn open_setting_text(params: &Value, inherit_if_absent: &str) -> String {
    match params.get("openEnabled").and_then(Value::as_bool) {
        Some(true) => format!(
            "开（端口 {}）",
            params.get("openPort").and_then(Value::as_i64).unwrap_or(0)
        ),
        Some(false) => "关".to_string(),
        None => inherit_if_absent.to_string(),
    }
}

/// 执行一条 Nexus 用户命令。
///
/// `bound_project` = 本次 AI 会话绑定的项目 id（见 `mcp.rs::BoundProject`）：
/// 项目/服务域命令只能落在它身上；`None`（会话没有有效工作目录）时这类命令一律拒绝。
pub async fn invoke(
    app: &AppHandle,
    command: &str,
    params: &Value,
    bound_project: Option<&str>,
) -> Result<Value, String> {
    if DESTRUCTIVE.contains(&command) && params.get("confirm").and_then(Value::as_bool) != Some(true) {
        return Err(format!(
            "「{}」是不可逆操作，需要在 params 里显式传 confirm: true（确认后才执行）",
            command
        ));
    }
    let state = app.state::<AppState>();

    // ① 项目边界：通用桥不能操作绑定项目之外的项目/服务
    if let Some(target) = target_project_id(command, params, |id| service_project_id(&state, id))? {
        let Some(bound) = bound_project else {
            return Err(
                "当前 AI 会话没有绑定项目（启动会话时未带有效工作目录），项目/服务类命令不可用"
                    .into(),
            );
        };
        if target != bound {
            return Err(format!(
                "权限边界：当前 AI 会话只允许操作绑定项目（{bound}），已拒绝操作其它项目（{target}）。如需操作其它项目，请在 Nexus 里切换到该项目后重新打开 AI 面板。"
            ));
        }
    }
    // ①b 文件类命令：即使路径在全局白名单里，也必须落在当前绑定项目内
    check_file_command_scope(&state, command, params, bound_project)?;

    // 创建服务的开关先校验：非法值不该先弹确认框再报错。
    // add_service 必须显式给出 restartMode/showFileTree（不能无脑套默认值）；
    // 模板可省略（沿用模板）。
    if command == "add_service" {
        // 工作目录：必须显式给出服务实际目录（空/缺省不能让后端静默兜底成项目根）
        required_add_service_cwd(params)?;
        if optional_restart_mode(params, command)?.is_none() {
            return Err(
                "add_service 必须传 restartMode：需要 AI 修改代码后重启的服务传 3，\
                 中间件/基础设施/不需要重启的传 0"
                    .into(),
            );
        }
        if optional_show_file_tree(params, command)?.is_none() {
            return Err(
                "add_service 必须传 showFileTree：源码型服务（前端/后端代码工程）传 true，\
                 中间件/基础设施/构建脚本传 false"
                    .into(),
            );
        }
        optional_open_settings(params, command)?;
    } else if command == "add_service_from_template" {
        optional_restart_mode(params, command)?;
        optional_show_file_tree(params, command)?;
        optional_open_settings(params, command)?;
    }

    // ② 能执行代码 / 改系统级持久化的命令：必须用户在界面点「允许一次」
    if NEEDS_USER_CONFIRM.contains(&command) {
        // 模板确认的 TOCTOU 防护（审计 S-04）：确认框展示的是此刻的模板；等用户点允许
        // 期间模板可能被 update/import 改掉（MCP 是并发的）。确认前取指纹，允许后复核。
        let template_fp_before = if command == "add_service_from_template" {
            let tid = params.get("templateId").and_then(Value::as_str).unwrap_or("");
            crate::commands::service::template_fingerprint(&state.db, tid).ok()
        } else {
            None
        };
        let (title, mut detail) =
            confirm_prompt(command, params, |id| template_summary(&state, id));
        // 工具命令的实际内容在服务配置里，confirm_prompt 拿不到：补一次查询，
        // 让用户看到"将执行什么"，而不是只看到一个 commandId。
        if command == "run_tool_command" {
            let service_id = params.get("serviceId").and_then(Value::as_str).unwrap_or("");
            let command_id = params.get("commandId").and_then(Value::as_str).unwrap_or("");
            match tool_command_text(&state, service_id, command_id) {
                Some(text) => detail.push_str(&format!("\n\n即将执行：{}", text)),
                None => detail.push_str("\n\n（读取工具命令内容失败；执行分支会再校验一次）"),
            }
        }
        // 打开工具确认原先只显示 serviceId —— 用户看不到将启动哪个程序。
        if command == "open_service_with_tool" {
            let service_id = params.get("serviceId").and_then(Value::as_str).unwrap_or("");
            match crate::commands::tools::open_tool_for_service(&state, service_id) {
                Some((name, executable, args)) => detail.push_str(&format!(
                    "\n\n将启动：{}（{} {}）",
                    name, executable, args
                )),
                None => detail.push_str("\n\n（未找到该服务绑定的打开工具；执行分支会再校验一次）"),
            }
        }
        // 模板的 env / 工具命令 / 绑定工具同样会改变「实际执行什么」，必须展示（值不展开）。
        if command == "add_service_from_template" {
            let template_id = params.get("templateId").and_then(Value::as_str).unwrap_or("");
            detail.push_str(&template_risk_notes(&state, template_id));
        }
        crate::commands::mcp_confirm::ask(app, &title, &detail).await?;
        if command == "add_service_from_template" {
            let tid = params.get("templateId").and_then(Value::as_str).unwrap_or("");
            let after = crate::commands::service::template_fingerprint(&state.db, tid).ok();
            if template_fp_before.is_some() && template_fp_before != after {
                return Err(
                    "模板在确认期间被修改（可能被 AI 或其它入口更新）。出于安全考虑已取消本次创建，请重新发起。"
                        .into(),
                );
            }
        }
    }
    let s = |key: &str| -> Result<String, String> {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(|v| v.to_string())
            .ok_or_else(|| format!("缺少字符串参数 {}", key))
    };
    let opt_s = |key: &str| -> Option<String> {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let b = |key: &str| -> Result<bool, String> {
        params
            .get(key)
            .and_then(Value::as_bool)
            .ok_or_else(|| format!("缺少布尔参数 {}", key))
    };
    let arr = |key: &str| -> Result<Vec<String>, String> {
        params
            .get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .ok_or_else(|| format!("缺少数组参数 {}", key))
    };
    let nested = |key: &str| -> Vec<String> { arr(key).unwrap_or_default() };

    // 事件里带项目 id（服务域）：前端只刷新相关项目，不做全量重载。
    // 删除/更新按服务 id 操作——必须在命令执行**前**查所属项目，删完就查不到了。
    let event_project = match command {
        "add_service" | "reorder_services" | "add_service_from_template" => params
            .get("projectId")
            .and_then(Value::as_str)
            .map(str::to_string),
        "update_service" | "delete_service" => params
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| service_project_id(&state, id)),
        "set_service_open_tool" => params
            .get("serviceId")
            .and_then(Value::as_str)
            .and_then(|id| service_project_id(&state, id)),
        _ => None,
    };

    let result = match command {
        // ── 项目 ──
        "get_projects" => to_value(crate::commands::project::get_projects(state)?),
        "get_project_detail" => {
            // 该命令返回结构化错误（AppError）；通用桥的错误类型是 String → 取 message 保持文案一致
            to_value(
                crate::commands::project::get_project_detail(state, s("projectId")?)
                    .map_err(|e| e.message)?,
            )
        }
        "add_project" => to_value(crate::commands::project::add_project(state, s("name")?, s("path")?)?),
        "update_project" => to_value(crate::commands::project::update_project(
            state,
            s("id")?,
            s("name")?,
            s("path")?,
        )?),
        "delete_project" => {
            to_value(crate::commands::project::delete_project(app.clone(), s("id")?).await?)
        }
        "duplicate_project" => to_value(crate::commands::project::duplicate_project(state, s("id")?)?),
        "toggle_pin_project" => to_value(crate::commands::project::toggle_pin_project(state, s("id")?)?),
        // ── 服务 ──
        "get_services" => to_value(crate::commands::service::get_services(state, s("projectId")?)?),
        "add_service" => to_value(crate::commands::service::add_service(
            app.clone(),
            from_params(params)?,
        ).await?),
        "update_service" => {
            to_value(crate::commands::service::update_service(app.clone(), from_params(params)?).await?)
        }
        "delete_service" => {
            to_value(crate::commands::service::delete_service(app.clone(), s("id")?).await?)
        }
        "reorder_services" => to_value(crate::commands::service::reorder_services(
            state,
            s("projectId")?,
            arr("orderedIds")?,
        )?),
        // ── 模板 ──
        "get_service_templates" => to_value(crate::commands::service::get_service_templates(state)?),
        "save_service_as_template" => {
            to_value(crate::commands::service::save_service_as_template(state, s("serviceId")?)?)
        }
        "add_service_from_template" => {
            let mode = optional_restart_mode(params, command)?;
            let show_file_tree = optional_show_file_tree(params, command)?;
            let (open_enabled, open_port) = optional_open_settings(params, command)?;
            let mut svc = crate::commands::service::add_service_from_template(
                state.clone(),
                s("projectId")?,
                s("templateId")?,
            )?;
            // 省略 = 沿用模板；显式传了才覆盖。AI 需要按服务类型判断，而不是一律套模板值。
            if let Some(mode) = mode {
                if svc.restart_mode != mode {
                    crate::commands::service::set_service_restart_mode(&state.db, &svc.id, mode)?;
                    svc.restart_mode = mode;
                }
            }
            if let Some(show) = show_file_tree {
                if svc.show_file_tree != show {
                    crate::commands::service::set_service_show_file_tree(
                        &state.db, &svc.id, show,
                    )?;
                    svc.show_file_tree = show;
                }
            }
            if open_enabled.is_some() || open_port.is_some() {
                let enabled = open_enabled.unwrap_or(svc.open_enabled);
                let port = open_port.unwrap_or(svc.open_port);
                crate::commands::service::set_service_open_settings(
                    &state.db, &svc.id, enabled, port,
                )?;
                svc.open_enabled = enabled;
                svc.open_port = port;
            }
            to_value(svc)
        }
        "create_service_template" => {
            to_value(crate::commands::service::create_service_template(state, from_params(params)?)?)
        }
        "update_service_template" => {
            to_value(crate::commands::service::update_service_template(state, from_params(params)?)?)
        }
        "delete_service_template" => {
            to_value(crate::commands::service::delete_service_template(state, s("id")?)?)
        }
        "reorder_service_templates" => to_value(crate::commands::service::reorder_service_templates(
            state,
            arr("orderedIds")?,
        )?),
        "export_service_templates" => to_value(crate::commands::template_io::export_service_templates(
            state,
            s("path")?,
            arr("ids")?,
        )?),
        "import_service_templates" => {
            to_value(crate::commands::template_io::import_service_templates(state, s("path")?)?)
        }
        // ── 进程 ──
        "start_service" => {
            let sid = s("serviceId")?;
            // 通用桥也必须走与语义工具相同的端口预检：否则 AI 改用 nexus_invoke
            // 就能绕过"冲突时不启动、不自动结束进程"的闸门
            if let Some(c) = crate::commands::process::check_service_start_conflict(
                app.clone(), sid.clone(),
            ).await? {
                let who = c.occupants.iter()
                    .map(|o| format!("{} (PID {})", o.name, o.pid))
                    .collect::<Vec<_>>()
                    .join("、");
                return Err(format!(
                    "端口 {} 已被 {} 占用，未启动；请先停止占用进程或改用其它端口",
                    c.port, who
                ));
            }
            crate::commands::process::start_service(app.clone(), sid.clone()).await?;
            // 与 UI 的 startSingleService 同口径：启动成功后挂上该服务的文件监听。
            // 监听失败不回滚启动，把原因带回给调用方（模型据此提示用户）。
            let watch_error = match service_project_id(&state, &sid) {
                Some(pid) => crate::commands::watcher::start_watching(
                    app.clone(), pid, Some(sid.clone()),
                ).await.err(),
                None => Some(format!("找不到服务所属项目: {}", sid)),
            };
            if let Some(e) = &watch_error {
                log::warn!("[mcp] 启动服务 {} 后挂文件监听失败: {}", sid, e);
            }
            Ok(json!({ "ok": true, "watch_error": watch_error }))
        }
        "stop_service" => {
            crate::commands::process::stop_service(app.clone(), s("serviceId")?).await?;
            Ok(json!({ "ok": true }))
        }
        "restart_service" => {
            crate::commands::process::restart_service(app.clone(), s("serviceId")?).await?;
            Ok(json!({ "ok": true }))
        }
        "start_project_services" => {
            let pid = s("projectId")?;
            let result = crate::commands::process::start_project_services(
                app.clone(), pid.clone(),
            ).await?;
            // 与 UI 的 startProjectServices 同口径：项目启动后启动项目级文件监听。
            // 被停止取消时停止动作已关监听，这里不能再开。
            if !result.cancelled {
                if let Err(e) = crate::commands::watcher::start_watching(app.clone(), pid, None).await {
                    log::warn!("[mcp] 启动项目后挂文件监听失败: {}", e);
                }
            }
            to_value(result.errors)
        }
        "stop_project_services" => to_value(
            crate::commands::process::stop_project_services(app.clone(), s("projectId")?).await?,
        ),
        "get_running" => to_value(crate::commands::process::get_running(app.clone()).await?),
        "get_service_logs" => {
            to_value(crate::commands::process::get_service_logs(app.clone(), s("serviceKey")?).await?)
        }
        "run_tool_command" => to_value(
            crate::commands::process::run_tool_command(
                state,
                app.clone(),
                s("serviceId")?,
                s("commandId")?,
                s("runId")?,
            )
            .await?,
        ),
        "stop_tool_command" => {
            crate::commands::process::stop_tool_command(state, s("runId")?).await?;
            Ok(json!({ "ok": true }))
        }
        "unfollow_service_log" => {
            to_value(crate::commands::process::unfollow_service_log(app.clone(), s("serviceId")?).await?)
        }
        "start_watching" => {
            crate::commands::watcher::start_watching(
                app.clone(), s("projectId")?, opt_s("serviceId"),
            ).await?;
            Ok(json!({ "ok": true }))
        }
        "stop_watching" => {
            crate::commands::watcher::stop_watching(
                app.clone(), s("projectId")?, opt_s("serviceId"),
            ).await?;
            Ok(json!({ "ok": true }))
        }
        // ── Node ──
        "get_node_runtime" => to_value(crate::commands::node::get_node_runtime()),
        "list_node_versions" => to_value(crate::commands::node::list_node_versions().await?),
        "set_nvm_mirrors" => to_value(
            crate::commands::node::set_nvm_mirrors(s("nodeMirror")?, s("npmMirror")?).await?,
        ),
        "install_node_version" => {
            to_value(crate::commands::node::install_node_version(s("version")?).await?)
        }
        "uninstall_node_version" => {
            to_value(crate::commands::node::uninstall_node_version(s("version")?).await?)
        }
        "use_node_version" => to_value(crate::commands::node::use_node_version(s("version")?).await?),
        "download_nvm_installer" => to_value(crate::commands::node::download_nvm_installer().await?),
        "run_nvm_installer" => to_value(crate::commands::node::run_nvm_installer().await?),
        // ── 打开工具 ──
        "list_open_tools" => to_value(crate::commands::tools::list_open_tools(state)?),
        "detect_and_add_open_tools" => to_value(
            crate::commands::tools::detect_and_add_open_tools(app.clone(), opt_s("scanDir")).await?,
        ),
        "save_open_tool" => to_value(crate::commands::tools::save_open_tool(state, from_params(params)?)?),
        "delete_open_tool" => {
            to_value(crate::commands::tools::delete_open_tool(state, s("id")?)?)
        }
        "get_open_tool_usage" => to_value(crate::commands::tools::get_open_tool_usage(state, s("id")?)?),
        "set_service_open_tool" => {
            crate::commands::tools::set_service_open_tool(state, s("serviceId")?, opt_s("toolId"))?;
            Ok(json!({ "ok": true }))
        }
        "list_service_open_tool_bindings" => to_value(
            crate::commands::tools::list_service_open_tool_bindings(state, s("projectId")?)?,
        ),
        "open_service_with_tool" => {
            crate::commands::tools::open_service_with_tool(state, s("serviceId")?)?;
            Ok(json!({ "ok": true }))
        }
        // ── 开机启动 ──
        "get_boot_runner_status" => {
            to_value(crate::commands::boot::get_boot_runner_status(app.clone()).await?)
        }
        "get_boot_services_status" => {
            to_value(crate::commands::boot::get_boot_services_status(app.clone()).await?)
        }
        "install_boot_runner" => {
            to_value(crate::commands::boot::install_boot_runner(app.clone(), s("mode")?).await?)
        }
        "uninstall_boot_runner" => {
            to_value(crate::commands::boot::uninstall_boot_runner(app.clone(), s("mode")?).await?)
        }
        "start_boot_runner" => {
            to_value(crate::commands::boot::start_boot_runner(app.clone(), s("mode")?).await?)
        }
        "stop_boot_runner" => {
            to_value(crate::commands::boot::stop_boot_runner(app.clone(), s("mode")?).await?)
        }
        "set_service_boot_enabled" => to_value(crate::commands::boot::set_service_boot_enabled(
            state,
            s("serviceId")?,
            b("enabled")?,
        )?),
        "get_autostart_enabled" => to_value(crate::commands::autostart::get_autostart_enabled()?),
        "set_autostart_enabled" => {
            crate::commands::autostart::set_autostart_enabled(b("enabled")?)?;
            Ok(json!({ "ok": true }))
        }
        // ── 打开/查看 ──
        "open_terminal" => {
            crate::commands::editor::open_terminal(state, s("path")?)?;
            Ok(json!({ "ok": true }))
        }
        "open_in_explorer" => {
            crate::commands::editor::open_in_explorer(state, s("path")?)?;
            Ok(json!({ "ok": true }))
        }
        "open_path_with_default_app" => {
            crate::commands::editor::open_path_with_default_app(state, s("path")?)?;
            Ok(json!({ "ok": true }))
        }
        "read_class_file" => to_value(crate::commands::editor::read_class_file(state, s("path")?).await?),
        "decompile_class" => to_value(crate::commands::editor::decompile_class(state, s("path")?).await?),
        "list_jar" => to_value(crate::commands::editor::list_jar(state, s("path")?, nested("nested")).await?),
        "read_jar_entry" => to_value(
            crate::commands::editor::read_jar_entry(state, s("path")?, nested("nested"), s("name")?).await?,
        ),
        // ── 布局/应用信息 ──
        "get_app_version" => to_value(crate::commands::app::get_app_version()),
        "get_app_paths" => to_value(crate::commands::app::get_app_paths()),
        "open_app_dir" => {
            crate::commands::app::open_app_dir(s("kind")?)?;
            Ok(json!({ "ok": true }))
        }
        "save_layout" => {
            let items: HashMap<String, String> = from_params(
                params.get("items").ok_or_else(|| "缺少 items 对象".to_string())?,
            )?;
            // AI 只能改面板几何 / 字号；安全设置（确认开关、npm 源）、更新提示缓存、
            // 托盘行为等一律只能由用户在设置界面改。
            if let Some(key) = items.keys().find(|key| !mcp_writable_layout_key(key)) {
                return Err(format!(
                    "布局键「{}」只能由用户在设置界面修改，AI 不能通过 save_layout 写入（可写的只有面板几何/字号）",
                    key
                ));
            }
            crate::commands::layout::save_layout(state, items)?;
            Ok(json!({ "ok": true }))
        }
        "load_layout" => to_value(crate::commands::layout::load_layout(state)?),
        "reset_layout" => to_value(crate::commands::layout::reset_layout(state)?),
        other => Err(format!("未知命令: {}（先用 nexus_commands 查询）", other)),
    }?;

    if let Some(kind) = mutation_kind(command) {
        // 服务域带上具体 id：界面在用户恰好编辑同一个服务时给出提示
        let changed_ids: Vec<String> = match command {
            "add_service" | "add_service_from_template" => result
                .get("id")
                .and_then(Value::as_str)
                .map(|id| vec![id.to_string()])
                .unwrap_or_default(),
            "update_service" | "delete_service" => params
                .get("id")
                .and_then(Value::as_str)
                .map(|id| vec![id.to_string()])
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        log::info!("[mcp] nexus_invoke 写操作: {}（kind={}）", command, kind);
        emit_changed(app, kind, event_project, changed_ids);
    }
    Ok(result)
}

/// 哪些命令会改数据、需要通知界面刷新（只列用户可见的域）。
fn mutation_kind(command: &str) -> Option<&'static str> {
    match command {
        "add_service" | "update_service" | "delete_service" | "reorder_services"
        | "add_service_from_template" => Some("services"),
        "save_service_as_template" | "create_service_template" | "update_service_template"
        | "delete_service_template" | "reorder_service_templates" | "import_service_templates" => {
            Some("templates")
        }
        "add_project" | "update_project" | "delete_project" | "duplicate_project"
        | "toggle_pin_project" => Some("projects"),
        "save_open_tool" | "delete_open_tool" | "detect_and_add_open_tools"
        | "set_service_open_tool" => Some("tools"),
        "set_service_boot_enabled" | "install_boot_runner" | "uninstall_boot_runner"
        | "start_boot_runner" | "stop_boot_runner" => Some("boot"),
        "install_node_version" | "uninstall_node_version" | "use_node_version"
        | "set_nvm_mirrors" | "run_nvm_installer" => Some("node"),
        "set_autostart_enabled" => Some("autostart"),
        "save_layout" | "reset_layout" => Some("layout"),
        _ => None,
    }
}

/// 服务里某条工具命令的实际命令行（确认框要让用户看到"将执行什么"）。
fn tool_command_text(state: &AppState, service_id: &str, command_id: &str) -> Option<String> {
    let json: String =
        crate::database::services::service_tool_commands(&state.db, service_id)?;
    let commands: Vec<crate::models::ToolCommand> = serde_json::from_str(&json).ok()?;
    commands
        .into_iter()
        .find(|c| c.id == command_id)
        .map(|c| c.command)
}

/// 模板 id → (名称, 命令, 工作目录)；查不到返回 None。
///
/// 只用于确认框展示"用户将要批准的到底是什么命令"——查不到时确认框仍会出现，
/// 真正的执行分支会再校验一次。
fn template_summary(
    state: &AppState,
    template_id: &str,
) -> Option<(String, String, String, String, i64)> {
    crate::database::templates::template_build_summary(&state.db, template_id)
}

/// 模板里会改变「实际执行什么」的字段（环境变量键、工具命令、绑定打开工具）——确认框要看到。
///
/// 2026-12-15 审计：`add_service_from_template` 的确认框只展示主命令/cwd/构建命令，
/// 模板里的 env（如 NODE_OPTIONS=--require evil.js）、工具命令与绑定工具全部隐藏。
fn template_risk_notes(state: &AppState, template_id: &str) -> String {
    let row: Option<(String, String, String)> =
        crate::database::templates::template_risk_row(&state.db, template_id);
    let Some((env, tools, tool_id)) = row else { return String::new() };
    let mut out = String::new();
    let keys = env_var_keys(&env);
    if !keys.is_empty() {
        out.push_str(&format!("\n模板环境变量键：{}（值不展开）", keys.join(", ")));
    }
    let tools = tools.trim();
    if !tools.is_empty() && tools != "[]" {
        let shown: String = tools.chars().take(300).collect();
        out.push_str(&format!("\n模板工具命令：{}", shown));
    }
    let tool_id = tool_id.trim();
    if !tool_id.is_empty() {
        let tool: Option<(String, String, String)> =
            crate::database::tools::open_tool_display(&state.db, tool_id);
        if let Some((name, exe, args)) = tool {
            out.push_str(&format!("\n模板绑定的打开工具：{}（{} {}）", name, exe, args));
        }
    }
    out
}

fn service_project_id(state: &AppState, service_id: &str) -> Option<String> {
    crate::database::services::service_project_id(&state.db, service_id)
}

fn from_params<T: DeserializeOwned>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|e| format!("参数不合法: {}", e))
}

fn to_value<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| format!("序列化命令结果失败: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 目录与分发必须同步：目录里列了命令、`invoke` 却没有分支，模型会拿到
    /// "未知命令"；加命令时只改一处是很容易犯的错（扫描源码而不是靠记忆）。
    #[test]
    fn catalog_entries_all_have_dispatch_arms() {
        let cat = catalog();
        let commands = cat["commands"].as_array().expect("commands 是数组");
        assert!(commands.len() >= 50, "命令目录过少，可能被误删: {}", commands.len());
        let source = include_str!("mcp_commands.rs");
        for entry in commands {
            let name = entry["name"].as_str().expect("命令名");
            assert!(
                source.contains(&format!("\"{}\" =>", name)),
                "目录里有命令 {}，但 invoke 没有对应分支",
                name
            );
        }
    }

    /// 近期新增的能力必须出现在目录里：文件监听命令、服务的就绪检查/崩溃自动重启、
    /// 模板的崩溃自动重启。模型只通过 `nexus_commands` 发现能力，漏列等于没实现。
    #[test]
    fn catalog_lists_watcher_and_new_config_fields() {
        let cat = catalog();
        let commands = cat["commands"].as_array().expect("commands 是数组");
        let find = |name: &str| {
            commands
                .iter()
                .find(|entry| entry["name"].as_str() == Some(name))
                .unwrap_or_else(|| panic!("目录缺少命令 {name}"))
        };
        for name in ["start_watching", "stop_watching"] {
            find(name);
        }
        for name in ["add_service", "update_service", "create_service_template", "update_service_template"] {
            let params = &find(name)["params"];
            assert!(params.get("crashRestart").is_some(), "{name} 未列出 crashRestart");
            assert!(params.get("buildCommand").is_some(), "{name} 未列出 buildCommand");
            assert!(params.get("buildTimeoutSecs").is_some(), "{name} 未列出 buildTimeoutSecs");
        }
        for name in ["add_service", "update_service"] {
            let params = &find(name)["params"];
            assert!(params.get("healthCheck").is_some(), "{name} 未列出 healthCheck");
        }
    }

    /// 文件监听命令必须按绑定项目校验，不能借通用桥操作其它项目
    #[test]
    fn watcher_commands_are_project_bound() {
        for command in ["start_watching", "stop_watching"] {
            let target = target_project_id(
                command,
                &json!({ "projectId": "p1", "serviceId": "s1" }),
                |_| None,
            )
            .expect("解析目标项目");
            assert_eq!(target.as_deref(), Some("p1"), "{command} 必须绑定项目");
        }
    }

    /// 确认清单不能写出目录里不存在的命令（改名/删命令时这里先炸，而不是运行时才发现）
    #[test]
    fn confirm_required_commands_exist_in_catalog() {
        let cat = catalog();
        let names: Vec<&str> = cat["commands"]
            .as_array()
            .expect("commands 是数组")
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        for cmd in NEEDS_USER_CONFIRM {
            assert!(
                names.contains(cmd),
                "确认清单里的「{}」不在命令目录里——改名时漏了同步？",
                cmd
            );
        }
        // 从模板建服务是 add_service 的等价物（模板命令可能刚被 AI 改过），不能漏
        assert!(NEEDS_USER_CONFIRM.contains(&"add_service_from_template"));
    }

    /// 确认框必须展示"要执行的命令"，但**不能展开环境变量的值**（可能是密钥）
    #[test]
    fn confirm_prompt_shows_command_but_hides_env_values() {
        let params = json!({
            "name": "svc",
            "command": "python app.py",
            "cwd": "D:/proj",
            "envVars": "API_KEY=super-secret\nDEBUG=1"
        });
        let (_, detail) = confirm_prompt("add_service", &params, |_| None);
        assert!(
            detail.contains("python app.py"),
            "批准的是命令本身，不能藏起来"
        );
        assert!(!detail.contains("super-secret"), "环境变量的值不能进确认框");
        assert!(detail.contains("2 项"), "应只报环境变量条数: {}", detail);
    }

    /// AI 不能通过 save_layout 改安全设置 / 行为偏好（白名单之外的一律拒绝）
    #[test]
    fn ai_cannot_change_its_own_confirm_setting() {
        assert!(!mcp_writable_layout_key(crate::commands::layout::KEY_MCP_CONFIRM));
        assert!(!mcp_writable_layout_key(crate::commands::layout::KEY_NPM_REGISTRY));
        assert!(!mcp_writable_layout_key("dsh_update_latest"));
        assert!(!mcp_writable_layout_key("dsh_update_outdated"));
        assert!(!mcp_writable_layout_key("close_to_tray"));
        assert!(!mcp_writable_layout_key("selected_project_id"));
        assert!(mcp_writable_layout_key("ai_panel_width"));
        assert!(mcp_writable_layout_key("left_panel_width"));
    }

    /// 顺带写入的"工具命令 / 开机启动"也要在确认框里说出来（不是只看主命令）
    #[test]
    fn confirm_prompt_mentions_boot_and_tool_commands() {
        let params = json!({
            "name": "svc",
            "command": "python app.py",
            "cwd": "D:/x",
            "envVars": "SECRET=topsecret-value",
            "bootEnabled": true,
            "bootCredentialMode": "password",
            "toolCommands": "[{\"name\":\"run\",\"command\":\"yarn build\"}]",
            "restartMode": 3,
            "openEnabled": true,
            "openPort": 8080
        });
        let (_, detail) = confirm_prompt("add_service", &params, |_| None);
        assert!(detail.contains("开机启动：开（password）"), "{}", detail);
        assert!(detail.contains("yarn build"), "工具命令也要展示: {}", detail);
        // 只展示键名（用户要能看出 NODE_OPTIONS 这类可提权的变量），值绝不展开
        assert!(detail.contains("环境变量键：SECRET"), "环境变量键名要展示: {}", detail);
        assert!(!detail.contains("topsecret-value"), "环境变量值不能进确认框: {}", detail);
        assert!(detail.contains("重启模式：3（仅 AI 修改后重启）"), "{}", detail);
        assert!(detail.contains("浏览器打开：开（端口 8080）"), "{}", detail);
    }

    /// 从模板建服务同样是被执行的命令：确认框必须展示模板里的实际命令
    #[test]
    fn confirm_prompt_for_template_shows_the_command() {
        let params = json!({ "projectId": "p", "templateId": "t1", "restartMode": 3, "openEnabled": false });
        let (_, detail) = confirm_prompt("add_service_from_template", &params, |id| {
            (id == "t1").then(|| {
                (
                    "tmpl".to_string(),
                    "python manage.py runserver".to_string(),
                    "D:/proj".to_string(),
                    "python manage.py collectstatic".to_string(),
                    600,
                )
            })
        });
        assert!(detail.contains("tmpl"), "应显示模板名: {}", detail);
        assert!(
            detail.contains("python manage.py runserver"),
            "批准的是将要执行的命令，不能藏起来: {}",
            detail
        );
        assert!(
            detail.contains("python manage.py collectstatic"),
            "模板里的重启前构建命令也要让用户看到: {}",
            detail
        );
        assert!(
            detail.contains("3（仅 AI 修改后重启）"),
            "显式传入的重启模式要写进确认框: {}",
            detail
        );
    }

    /// MCP 创建服务不替 AI 做决定：缺省 = None（add_service 由调用方要求必填），越界拒绝。
    #[test]
    fn mcp_creation_restart_and_open_settings_are_explicit() {
        assert_eq!(optional_restart_mode(&json!({}), "add_service").unwrap(), None);
        assert_eq!(
            optional_restart_mode(&json!({ "restartMode": 3 }), "add_service").unwrap(),
            Some(3)
        );
        assert_eq!(
            optional_restart_mode(&json!({ "restartMode": 2 }), "add_service_from_template").unwrap(),
            Some(2)
        );
        assert!(optional_restart_mode(&json!({ "restartMode": 4 }), "add_service").is_err());
        assert!(optional_restart_mode(&json!({ "restartMode": "3" }), "add_service").is_err());

        // 浏览器打开：缺省 = None（沿用模板/默认关）；类型与端口都要校验
        assert_eq!(optional_open_settings(&json!({}), "add_service").unwrap(), (None, None));
        assert_eq!(
            optional_open_settings(&json!({ "openEnabled": true, "openPort": 3000 }), "add_service")
                .unwrap(),
            (Some(true), Some(3000))
        );
        assert!(optional_open_settings(&json!({ "openEnabled": "true" }), "add_service").is_err());
        assert!(optional_open_settings(&json!({ "openPort": 70000 }), "add_service").is_err());
    }

    /// 目录树开关同 restartMode 一样按服务判断：缺省 = None（add_service 要求必填），
    /// 类型错误拒绝；从模板添加省略则沿用模板。
    #[test]
    fn mcp_creation_show_file_tree_is_explicit() {
        assert_eq!(optional_show_file_tree(&json!({}), "add_service").unwrap(), None);
        assert_eq!(
            optional_show_file_tree(&json!({ "showFileTree": true }), "add_service").unwrap(),
            Some(true)
        );
        assert_eq!(
            optional_show_file_tree(&json!({ "showFileTree": false }), "add_service_from_template")
                .unwrap(),
            Some(false)
        );
        assert!(optional_show_file_tree(&json!({ "showFileTree": "true" }), "add_service").is_err());
    }

    /// add_service 的 cwd 必填：缺失/空白/类型错误在弹确认框之前就报错，
    /// 避免模型省成项目根或空串（服务随后起不来或跑在父目录）。
    #[test]
    fn add_service_requires_explicit_cwd() {
        assert!(required_add_service_cwd(&json!({})).is_err(), "缺省必须报错");
        assert!(required_add_service_cwd(&json!({ "cwd": "   " })).is_err(), "空白必须报错");
        assert!(required_add_service_cwd(&json!({ "cwd": 3 })).is_err(), "类型错误必须报错");
        assert_eq!(
            required_add_service_cwd(&json!({ "cwd": " D:/a/b " })).unwrap(),
            "D:/a/b"
        );
    }

    /// 目录里必须列出 showFileTree（模型只通过 nexus_commands 发现参数）；
    /// 否则 AI 走 nexus_invoke 时不知道要判断目录树。
    #[test]
    fn add_service_catalog_lists_show_file_tree() {
        let cat = catalog();
        let add = cat["commands"]
            .as_array()
            .expect("commands 是数组")
            .iter()
            .find(|e| e["name"].as_str() == Some("add_service"))
            .expect("目录缺少 add_service");
        assert!(add["params"].get("showFileTree").is_some(), "add_service 未列出 showFileTree");
    }

    /// 目录里的 cwd 说明必须明确"服务实际所在目录，不是项目根/上级目录"：
    /// 模型只按目录发现参数，措辞含糊时它会省成项目根（服务在子目录时即父目录）。
    #[test]
    fn add_service_catalog_demands_exact_cwd() {
        let cat = catalog();
        let add = cat["commands"]
            .as_array()
            .expect("commands 是数组")
            .iter()
            .find(|e| e["name"].as_str() == Some("add_service"))
            .expect("目录缺少 add_service");
        let cwd = add["params"]["cwd"].as_str().expect("cwd 参数说明");
        assert!(cwd.contains("实际"), "cwd 说明必须强调实际目录: {}", cwd);
        assert!(cwd.contains("上级"), "cwd 说明必须禁止上级目录: {}", cwd);
        let desc = add["description"].as_str().expect("描述");
        assert!(desc.contains("实际所在目录"), "描述必须要求精确 cwd: {}", desc);
    }

    /// 项目边界：直接带 projectId / 项目 id / 服务 id 三类都要解析出目标项目；
    /// 全局域命令返回 None；服务不存在时必须报错而不是当作"无目标"放行。
    #[test]
    fn target_project_resolves_project_and_service_commands() {
        let owner = |id: &str| (id == "svc-1").then(|| "proj-1".to_string());
        assert_eq!(
            target_project_id("get_services", &json!({ "projectId": "proj-2" }), owner).unwrap(),
            Some("proj-2".to_string())
        );
        assert_eq!(
            target_project_id("delete_project", &json!({ "id": "proj-3" }), owner).unwrap(),
            Some("proj-3".to_string())
        );
        assert_eq!(
            target_project_id("start_service", &json!({ "serviceId": "svc-1" }), owner).unwrap(),
            Some("proj-1".to_string())
        );
        assert_eq!(
            target_project_id(
                "save_service_as_template",
                &json!({ "serviceId": "svc-1" }),
                owner
            )
            .unwrap(),
            Some("proj-1".to_string())
        );
        assert_eq!(
            target_project_id("get_service_logs", &json!({ "serviceKey": "svc-1" }), owner)
                .unwrap(),
            Some("proj-1".to_string())
        );
        assert_eq!(
            target_project_id("get_projects", &json!({}), owner).unwrap(),
            None,
            "全局域命令不参与绑定项目校验"
        );
        assert!(
            target_project_id("start_service", &json!({ "serviceId": "svc-404" }), owner).is_err(),
            "解析不到目标项目不能当作全局命令放行"
        );
    }

    /// 不可逆标记只能两处一致：目录里 `destructive` 与 `DESTRUCTIVE` 列表。
    #[test]
    fn destructive_flags_match_the_guard_list() {
        let cat = catalog();
        for entry in cat["commands"].as_array().expect("commands 是数组") {
            let name = entry["name"].as_str().expect("命令名");
            let flagged = entry["destructive"].as_bool().expect("destructive");
            assert_eq!(
                flagged,
                DESTRUCTIVE.contains(&name),
                "命令 {} 的 destructive 标记与 DESTRUCTIVE 列表不一致",
                name
            );
            if flagged {
                assert!(
                    entry["params"].get("confirm").is_some(),
                    "不可逆命令 {} 的参数示例里应包含 confirm",
                    name
                );
            }
        }
    }

    /// 审计：`mutation_kind` 的字符串取值与前端 `NexusDataChanged.kind` 联合类型靠人工对齐。
    /// 改了 / 删了某个域，这里的映射与「恰好 8 个取值」的断言会先红。
    #[test]
    fn mutation_kind_matches_frontend_union() {
        let pairs: &[(&str, &str)] = &[
            ("add_service", "services"),
            ("update_service", "services"),
            ("delete_service", "services"),
            ("reorder_services", "services"),
            ("add_service_from_template", "services"),
            ("save_service_as_template", "templates"),
            ("create_service_template", "templates"),
            ("update_service_template", "templates"),
            ("delete_service_template", "templates"),
            ("reorder_service_templates", "templates"),
            ("import_service_templates", "templates"),
            ("add_project", "projects"),
            ("update_project", "projects"),
            ("delete_project", "projects"),
            ("duplicate_project", "projects"),
            ("toggle_pin_project", "projects"),
            ("save_open_tool", "tools"),
            ("delete_open_tool", "tools"),
            ("detect_and_add_open_tools", "tools"),
            ("set_service_open_tool", "tools"),
            ("set_service_boot_enabled", "boot"),
            ("install_boot_runner", "boot"),
            ("uninstall_boot_runner", "boot"),
            ("start_boot_runner", "boot"),
            ("stop_boot_runner", "boot"),
            ("install_node_version", "node"),
            ("uninstall_node_version", "node"),
            ("use_node_version", "node"),
            ("set_nvm_mirrors", "node"),
            ("run_nvm_installer", "node"),
            ("set_autostart_enabled", "autostart"),
            ("save_layout", "layout"),
            ("reset_layout", "layout"),
        ];
        for (cmd, want) in pairs {
            assert_eq!(mutation_kind(cmd), Some(*want), "命令 {cmd} 的变更域不对");
        }
        // 只读命令不得触发界面刷新
        assert_eq!(mutation_kind("get_services"), None);
        assert_eq!(mutation_kind("get_running"), None);
        // 覆盖前端联合类型的全部 8 个取值
        let mut kinds: Vec<&str> = pairs.iter().map(|(_, k)| *k).collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(
            kinds,
            vec!["autostart", "boot", "layout", "node", "projects", "services", "templates", "tools"]
        );
    }
}
