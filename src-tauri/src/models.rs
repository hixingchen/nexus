use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: String,
    pub pinned: bool,
    pub sort_index: i32,
}

/// 构建超时默认值（秒）：重启前构建未配置超时时使用
pub const DEFAULT_BUILD_TIMEOUT_SECS: i64 = 600;

/// 工具命令定义
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCommand {
    pub id: String,
    pub name: String,
    pub command: String,
    /// 执行超时（秒）：缺省 = 默认 60 秒；0 = 不限制（长构建类命令）；
    /// 正数 = 该秒数。超时会终止进程树（见 commands::process::run_tool_command）
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// 外部打开工具（服务右键「用 XX 打开」）
///
/// 新模型：executable（程序路径）+ args（参数模板，`{path}` 参数化注入，不经过 shell）。
/// command 为已废弃的整串命令（仅历史行使用：executable 为空时后端按旧格式执行）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenTool {
    pub id: String,
    pub name: String,
    pub command: String,
    pub executable: String,
    pub args: String,
}

/// 服务 ↔ 打开工具绑定
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceOpenToolBinding {
    pub service_id: String,
    pub tool_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Service {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,    // JSON array, e.g. ["./src", "./lib"]
    pub watch_include: String,  // glob patterns, one per line, e.g. *\n*.ts
    pub watch_exclude: String,  // patterns to exclude, one per line
    pub env_vars: String,       // KEY=VALUE per line (dotenv format)
    /// 0=关闭监听, 1=确认重启, 2=自动重启, 3=仅 AI 修改后重启（不挂文件监听）
    pub restart_mode: i32,
    pub enabled: bool,
    pub show_file_tree: bool,
    /// 是否在服务卡片上显示「打开」按钮。默认关：后端/数据库等服务不需要浏览器打开。
    pub open_enabled: bool,
    /// 指定打开端口；0 = 自动（唯一监听端口时直接用它）
    pub open_port: i32,
    pub sort_index: i32,
    pub tool_commands: String,  // JSON array of ToolCommand
    /// 重启前构建命令（空串 = 不构建）。
    ///
    /// 只在**重启**路径执行：手动重启、模式 1/2 的文件变更重启、模式 3 的 AI 改动重启。
    /// 启动（start/start_project）、开机启动、崩溃自动重启都不执行——那些路径只跑 `command`。
    pub build_command: String,
    /// 构建超时（秒）：0 = 不限制；默认 600
    pub build_timeout_secs: i64,
    /// 是否由开机启动器在登录前启动（`enabled=false` 时被抑制）
    pub boot_enabled: bool,
    /// 开机启动顺序（与展示用的 `sort_index` 解耦：拖拽排序不能改变启动顺序）
    pub boot_order: i32,
    /// 就绪检查 JSON（空串 = 进程存活即算就绪）
    pub boot_check: String,
    /// 就绪检查失败时是否阻断后续服务
    pub boot_required: bool,
    /// 开机启动凭据模式：`s4u`（不保存密码）或 `password`（保存凭据）
    pub boot_credential_mode: String,
    /// 本地服务的就绪检查 JSON（空串 = 进程存活即就绪；与 boot_check 同形状）
    pub health_check: String,
    /// 本地就绪检查未通过时是否阻塞「全部启动」的后续服务（默认阻断）。
    ///
    /// 关闭后检查仍用于运行态 ready/unready 判定与自动重启探测，只是批量启动
    /// 不再等它就绪——前后端这类互不依赖的服务可以并行拉起。
    pub health_required: bool,
    /// 稳定运行后崩溃是否自动重启（默认开）。
    ///
    /// 本地服务由后端监督器执行，开机启动服务由 runner 执行；两者共用这一项。
    /// 启动失败（运行不足 10 秒）始终不自动重启，与开关无关。
    pub crash_restart: bool,
}

/// 服务模板：跨项目复用的服务配置（独立于项目，复制到项目时值拷贝）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceTemplate {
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
    /// 从模板添加服务时一并复制的「打开」配置
    pub open_enabled: bool,
    pub open_port: i32,
    pub tool_commands: String,
    /// 重启前构建命令（空串 = 不构建）；从模板添加服务时复制
    pub build_command: String,
    /// 构建超时（秒）：0 = 不限制；默认 600
    pub build_timeout_secs: i64,
    /// 模板携带的默认打开工具（从模板添加服务时复制为新服务的绑定）
    pub open_tool_id: String,
    /// 从模板添加服务时一并复制的崩溃自动重启开关（默认开）
    pub crash_restart: bool,
    pub created_at: String,
}

/// 项目详情：项目信息 + 其下所有服务。
///
/// `services` 是**给前端缓存用的传输字段**，不是第二个真相来源：前端收到后立即写入
/// `svcCacheStore`，所有组件从那里读（见架构审计 ARCH-18）。改这个字段前先确认
/// 前端那唯一一处写入点仍成立。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDetail {
    pub project: Project,
    pub services: Vec<Service>,
}
