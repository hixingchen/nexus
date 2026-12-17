//! 服务 / 项目的只读仓储（数据库访问层第二批）。
//!
//! 把散在命令层与 core 的几处单条 `SELECT` 收进来：项目引用列表（MCP 绑定项目用）、
//! 服务 open_port、工具命令执行所需的服务信息、开机启动 manifest 所需的服务行。
//! 返回类型与调用方语义一一对应（错误文案保持不变）。

use super::Database;

/// MCP 绑定项目用：项目引用三字段。
#[derive(Debug, Clone)]
pub struct ProjectRef {
    pub id: String,
    pub name: String,
    pub path: String,
}

/// 工具命令执行所需的服务信息。
#[derive(Debug, Clone)]
pub struct ServiceToolInfo {
    pub name: String,
    pub cwd: String,
    pub project_id: String,
    pub tool_commands: String,
}

/// 开机启动 manifest 所需的服务行（已按 boot_order, sort_index, name 排序）。
#[derive(Debug, Clone)]
pub struct BootServiceRow {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub env_vars: String,
    pub boot_check: String,
    pub boot_required: bool,
    pub boot_order: i32,
    pub crash_restart: bool,
}

/// 启动/重启/构建服务读取的运行时配置行（`commands::process::ServiceInfo` 的数据库侧）。
#[derive(Debug, Clone)]
pub struct RuntimeServiceRow {
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub project_id: String,
    pub env_vars: String,
    pub boot_enabled: bool,
    pub boot_credential_mode: String,
    pub health_check: String,
    pub crash_restart: bool,
    pub build_command: String,
    pub build_timeout_secs: i64,
}

/// 批量启动读取的服务列。抽成常量供测试直接用真实 schema 校验列名——
/// 列名写错只会在运行时报 "no such column"（用户点「全部启动」才炸）。
pub const PROJECT_START_SELECT: &str =
    "SELECT id, name, command, cwd, env_vars, open_port, boot_enabled, boot_credential_mode, \
     health_check, health_required, crash_restart \
     FROM services WHERE project_id=?1 AND enabled=1 ORDER BY sort_index";

/// 批量启动读取的服务行。
#[derive(Debug, Clone)]
pub struct ProjectStartRow {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub env_vars: String,
    pub open_port: i32,
    pub boot_enabled: bool,
    pub boot_credential_mode: String,
    pub health_check: String,
    pub health_required: bool,
    pub crash_restart: bool,
}

impl Database {
    /// 全部项目的引用列表（id, name, path）。
    pub fn list_project_refs(&self) -> Result<Vec<ProjectRef>, String> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, name, path FROM projects")
                .map_err(|e| format!("查询项目列表失败: {}", e))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(ProjectRef {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        path: r.get(2)?,
                    })
                })
                .map_err(|e| format!("读取项目数据失败: {}", e))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| format!("解析项目数据失败: {}", e))?);
            }
            Ok(out)
        })
    }

    /// 服务的 open_port（0 = 自动）。服务不存在 → 报「服务不存在或读取端口失败」。
    pub fn service_open_port(&self, service_id: &str) -> Result<i32, String> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT open_port FROM services WHERE id=?1",
                [service_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("服务不存在或读取端口失败: {}", e))
        })
    }

    /// 工具命令执行所需的服务信息。服务不存在 → 报「服务不存在」。
    pub fn service_tool_info(&self, service_id: &str) -> Result<ServiceToolInfo, String> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT name, cwd, project_id, tool_commands FROM services WHERE id=?1",
                [service_id],
                |row| {
                    Ok(ServiceToolInfo {
                        name: row.get("name")?,
                        cwd: row.get("cwd")?,
                        project_id: row.get("project_id")?,
                        tool_commands: row.get("tool_commands")?,
                    })
                },
            )
            .map_err(|e| format!("服务不存在: {}", e))
        })
    }

    /// 开机启动 manifest 的服务行：boot_enabled=1 且凭据模式匹配，按顺序排好。
    pub fn boot_service_rows(&self, mode: &str) -> Result<Vec<BootServiceRow>, String> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, project_id, name, command, cwd, env_vars, boot_check, boot_required, \
                     boot_order, crash_restart FROM services \
                     WHERE boot_enabled=1 AND boot_credential_mode=?1 \
                     ORDER BY boot_order, sort_index, name",
                )
                .map_err(|e| format!("查询开机启动服务失败: {}", e))?;
            let rows = stmt
                .query_map([mode], |row| {
                    Ok(BootServiceRow {
                        id: row.get("id")?,
                        project_id: row.get("project_id")?,
                        name: row.get("name")?,
                        command: row.get("command")?,
                        cwd: row.get("cwd")?,
                        env_vars: row.get("env_vars")?,
                        boot_check: row.get("boot_check")?,
                        boot_required: row.get::<_, i32>("boot_required")? != 0,
                        boot_order: row.get("boot_order")?,
                        crash_restart: row.get::<_, i32>("crash_restart")? != 0,
                    })
                })
                .map_err(|e| format!("读取开机启动服务失败: {}", e))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| format!("解析开机启动服务失败: {}", e))?);
            }
            Ok(out)
        })
    }

    /// 启动/重启/构建服务所需的一行配置。服务不存在 → 报「服务不存在」。
    pub fn runtime_service_row(&self, service_id: &str) -> Result<RuntimeServiceRow, String> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT name, command, cwd, project_id, env_vars, boot_enabled, boot_credential_mode, health_check, crash_restart, build_command, build_timeout_secs \
                 FROM services WHERE id=?1",
                [service_id],
                |row| {
                    Ok(RuntimeServiceRow {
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
                    })
                },
            )
            .map_err(|e| format!("服务不存在: {}", e))
        })
    }

    /// 批量启动读取的服务行（按 sort_index）。
    pub fn project_start_rows(&self, project_id: &str) -> Result<Vec<ProjectStartRow>, String> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(PROJECT_START_SELECT)
                .map_err(|e| format!("查询项目服务列表失败: {}", e))?;
            let rows = stmt
                .query_map([project_id], |row| {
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
                })
                .map_err(|e| format!("读取项目服务数据失败: {}", e))?;
            let mut svcs = Vec::new();
            for r in rows {
                svcs.push(r.map_err(|e| format!("解析项目服务数据失败: {}", e))?);
            }
            Ok(svcs)
        })
    }

    /// 项目下所有服务 id（停止项目时逐个停进程用；不过滤 enabled）。
    pub fn service_ids_for_project(&self, project_id: &str) -> Result<Vec<String>, String> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT id FROM services WHERE project_id=?1")
                .map_err(|e| format!("查询项目服务失败: {}", e))?;
            let rows = stmt
                .query_map([project_id], |row| row.get::<_, String>(0))
                .map_err(|e| format!("读取项目服务失败: {}", e))?;
            let mut ids = Vec::new();
            for r in rows {
                ids.push(r.map_err(|e| format!("解析项目服务失败: {}", e))?);
            }
            Ok(ids)
        })
    }
}

/// 项目下所有服务的 cwd（MCP 文件命令的权限边界根）。
pub fn service_cwds_for_project(db: &Database, project_id: &str) -> Vec<String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT cwd FROM services WHERE project_id=?1")
            .map_err(|e| format!("查询服务目录失败: {}", e))?;
        let rows = stmt
            .query_map([project_id], |r| r.get::<_, String>(0))
            .map_err(|e| format!("查询服务目录失败: {}", e))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("读取服务目录失败: {}", e))?);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 服务的工具命令 JSON 文本（确认框展示「将执行什么」）。
pub fn service_tool_commands(db: &Database, service_id: &str) -> Option<String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT tool_commands FROM services WHERE id=?1",
            [service_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("查询服务失败: {}", e))
    })
    .ok()
}

/// 服务所属项目 id。
pub fn service_project_id(db: &Database, service_id: &str) -> Option<String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT project_id FROM services WHERE id=?1",
            [service_id],
            |r| r.get::<_, String>(0),
        )
        .map_err(|e| format!("查询服务所属项目失败: {}", e))
    })
    .ok()
}
