//! 服务模板的导出读取 / 导入写入（数据库访问层第八批）。
//!
//! 从 `commands/template_io.rs` 迁出 SQL：导出查询（LEFT JOIN 工具名）、导入时的重名计数、
//! 工具按名字查找、下一个 sort_index、模板 INSERT。文件格式（camelCase）的 DTO 定义
//! `ExportedTemplate` 也移到这里，由 `commands::template_io` `pub use` 保持原路径。

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use super::Database;

/// 导出文件里的单个模板。与 ServiceTemplate 两点不同：
/// - **没有 id**：导入方自己生成——跨机复制会撞 id，同机重复导入也会与源模板冲突
/// - **openToolName 而不是 openToolId**：工具 id 是本机工具库的主键，换台机器指向别的
///   工具或压根不存在（静默指错）。名字是两台机器之间唯一有意义的标识
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedTemplate {
    pub name: String,
    pub command: String,
    pub cwd: String,
    #[serde(default)]
    pub watch_paths: String,
    #[serde(default)]
    pub watch_include: String,
    #[serde(default)]
    pub watch_exclude: String,
    #[serde(default)]
    pub env_vars: String,
    #[serde(default)]
    pub restart_mode: i32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub show_file_tree: bool,
    /// 旧版导出文件没有这两个字段：默认关闭，导入后不影响既有行为
    #[serde(default)]
    pub open_enabled: bool,
    #[serde(default)]
    pub open_port: i32,
    #[serde(default)]
    pub tool_commands: String,
    /// 重启前构建命令；旧版导出文件没有这个字段 → 不构建（不改变既有行为）
    #[serde(default)]
    pub build_command: String,
    /// 构建超时（秒）；旧版导出文件没有 → 默认 600
    #[serde(default = "default_build_timeout_secs")]
    pub build_timeout_secs: i64,
    #[serde(default)]
    pub open_tool_name: String,
    /// 崩溃自动重启开关；旧版导出文件没有这个字段 → 默认开启（不改变既有行为）
    #[serde(default = "default_crash_restart")]
    pub crash_restart: bool,
}

/// serde 对旧导出文件的默认值；只被 serde 按路径调用。
#[allow(dead_code)]
fn default_crash_restart() -> bool {
    true
}

#[allow(dead_code)]
fn default_build_timeout_secs() -> i64 {
    crate::models::DEFAULT_BUILD_TIMEOUT_SECS
}

/// 收集要导出的模板（ids 为空 = 全部）；`conn` 由调用方给（命令/测试可注入连接）。
pub fn collect_export_templates(
    conn: &Connection,
    ids: &[String],
) -> Result<Vec<ExportedTemplate>, String> {
    // LEFT JOIN 取工具名：没绑工具时 tool_name 为空
    let mut stmt = conn
        .prepare(
            "SELECT t.name, t.command, t.cwd, t.watch_paths, t.watch_include, t.watch_exclude,
                t.env_vars, t.restart_mode, t.enabled, t.show_file_tree, t.open_enabled, t.open_port,
                t.tool_commands, t.build_command, t.build_timeout_secs, t.crash_restart, t.id,
                COALESCE(o.name, '') AS tool_name
         FROM service_templates t
         LEFT JOIN open_tools o ON o.id = t.open_tool_id
         ORDER BY t.sort_index, t.name",
        )
        .map_err(|e| format!("查询模板失败: {}", e))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>("id")?,
                ExportedTemplate {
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
                    open_tool_name: row.get("tool_name")?,
                    crash_restart: row.get::<_, i32>("crash_restart")? != 0,
                },
            ))
        })
        .map_err(|e| format!("查询模板失败: {}", e))?;
    let all = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("查询模板失败: {}", e))?;

    Ok(if ids.is_empty() {
        all.into_iter().map(|(_, t)| t).collect()
    } else {
        all.into_iter()
            .filter(|(id, _)| ids.contains(id))
            .map(|(_, t)| t)
            .collect()
    })
}

/// 与库里已有模板同名的数量（导入时只统计、不改名）。
pub fn template_name_count(conn: &Connection, name: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM service_templates WHERE name=?1",
        [name],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// 本机工具库里按名字找一个打开工具 id（找不到 → None）。
pub fn open_tool_id_by_name(conn: &Connection, name: &str) -> Option<String> {
    conn.query_row(
        "SELECT id FROM open_tools WHERE name=?1 LIMIT 1",
        [name],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// 新模板的 sort_index：现有最大值 + 1（空表从 0 开始）。
pub fn next_template_sort_index(conn: &Connection) -> i32 {
    conn.query_row(
        "SELECT COALESCE(MAX(sort_index), -1) + 1 FROM service_templates",
        [],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// 导入时写入一条模板的字段（已由调用方校验并归一化）。
pub struct NewTemplate<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub command: &'a str,
    pub cwd: &'a str,
    pub watch_paths: &'a str,
    pub watch_include: &'a str,
    pub watch_exclude: &'a str,
    pub env_vars: &'a str,
    pub restart_mode: i32,
    pub enabled: i32,
    pub show_file_tree: i32,
    pub open_enabled: i32,
    pub open_port: i32,
    pub sort_index: i32,
    pub tool_commands: &'a str,
    pub build_command: &'a str,
    pub build_timeout_secs: i64,
    pub open_tool_id: &'a str,
    pub crash_restart: i32,
}

/// 写入一条导入的模板（列清单用 `SERVICE_TEMPLATE_COLUMNS` 单一来源）。
pub fn insert_template(conn: &Connection, t: &NewTemplate<'_>) -> Result<(), String> {
    conn.execute(
        &format!(
            "INSERT INTO service_templates ({}) VALUES ({})",
            super::SERVICE_TEMPLATE_COLUMNS,
            super::named_placeholders(super::SERVICE_TEMPLATE_COLUMNS),
        ),
        rusqlite::named_params! {
            ":id": t.id, ":name": t.name, ":command": t.command, ":cwd": t.cwd,
            ":watch_paths": t.watch_paths, ":watch_include": t.watch_include,
            ":watch_exclude": t.watch_exclude, ":env_vars": t.env_vars,
            ":restart_mode": t.restart_mode, ":enabled": t.enabled, ":show_file_tree": t.show_file_tree,
            ":open_enabled": t.open_enabled, ":open_port": t.open_port,
            ":sort_index": t.sort_index, ":tool_commands": t.tool_commands,
            ":build_command": t.build_command, ":build_timeout_secs": t.build_timeout_secs,
            ":open_tool_id": t.open_tool_id,
            ":crash_restart": t.crash_restart,
        },
    )
    .map_err(|e| format!("导入模板失败: {}", e))?;
    Ok(())
}

/// 模板的构建/执行摘要（确认框展示「将要批准什么命令」）：名称、命令、cwd、构建命令、构建超时。
pub fn template_build_summary(
    db: &Database,
    template_id: &str,
) -> Option<(String, String, String, String, i64)> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT name, command, cwd, build_command, build_timeout_secs \
             FROM service_templates WHERE id=?1",
            [template_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(|e| format!("查询模板失败: {}", e))
    })
    .ok()
}

/// 模板里会改变「实际执行什么」的字段：env 文本、工具命令 JSON、绑定打开工具 id。
pub fn template_risk_row(
    db: &Database,
    template_id: &str,
) -> Option<(String, String, String)> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT env_vars, tool_commands, open_tool_id FROM service_templates WHERE id=?1",
            [template_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| format!("查询模板失败: {}", e))
    })
    .ok()
}
