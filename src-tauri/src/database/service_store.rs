//! 服务 / 服务模板 CRUD 的数据库写入层（数据库访问层第十一批，最后一批）。
//!
//! 从 `commands/service.rs` 迁出全部 34 处 SQL：服务的新增/更新/删除/排序/收藏外字段
//! 局部更新（restart_mode / show_file_tree / open 设置）、模板的列表/另存/指纹/套用/
//! 排序/删除/编辑/新建。校验（端口合法性、配置目录白名单收口、kind/命令校验）、
//! 监听热刷新、manifest 同步、进程停止等仍留在命令层。
//!
//! 这一层直接收「已校验、已归一化」的值：错误文案保留命令层原有措辞（调用方会原样上抛）。

use super::Database;
use crate::models::{Service, ServiceTemplate};
use rusqlite::{Connection, OptionalExtension};

/// 同一项目内不允许两个服务声明同一个「打开端口」。
///
/// `open_enabled=false` 或 `open_port=0`（自动）不参与——它们没有固定端口声明。
/// 更新时用 `exclude_id` 排除自己；从模板添加/新建服务时传 None。
pub fn ensure_open_port_unique(
    conn: &Connection,
    project_id: &str,
    open_enabled: bool,
    open_port: i32,
    exclude_id: Option<&str>,
) -> Result<(), String> {
    if !open_enabled || open_port <= 0 {
        return Ok(());
    }
    let other: Option<String> = conn
        .query_row(
            "SELECT name FROM services \
             WHERE project_id=?1 AND open_enabled=1 AND open_port=?2 AND id<>?3 \
             ORDER BY sort_index LIMIT 1",
            rusqlite::params![project_id, open_port, exclude_id.unwrap_or("")],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("检查端口冲突失败: {}", e))?;
    match other {
        Some(name) => Err(format!(
            "打开端口 {} 已被本项目服务「{}」使用，请换一个端口",
            open_port, name
        )),
        None => Ok(()),
    }
}

/// 项目是否存在（读失败按 false——新增服务的旧语义：查不到项目就报「所属项目不存在」）。
pub fn project_exists_loose(conn: &Connection, project_id: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM projects WHERE id=?1",
        [project_id],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// 项目是否存在（严格：读失败保留错误；模板套用路径用）。
pub fn project_exists(conn: &Connection, project_id: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM projects WHERE id=?1",
        [project_id],
        |r| r.get(0),
    )
    .map_err(|e| format!("校验所属项目失败: {}", e))
}

/// 项目下服务最大的 sort_index（空表 -1）；读失败 → -1（新增服务旧语义）。
pub fn max_service_sort_index_loose(conn: &Connection, project_id: &str) -> i32 {
    conn.query_row(
        "SELECT COALESCE(MAX(sort_index), -1) FROM services WHERE project_id=?1",
        [project_id],
        |r| r.get(0),
    )
    .unwrap_or(-1)
}

/// 项目下服务最大的 sort_index（空表 -1）；读失败返回错误（模板套用路径用）。
pub fn max_service_sort_index(conn: &Connection, project_id: &str) -> Result<i32, String> {
    conn.query_row(
        "SELECT COALESCE(MAX(sort_index), -1) FROM services WHERE project_id=?1",
        [project_id],
        |r| r.get(0),
    )
    .map_err(|e| format!("读取服务排序失败: {}", e))
}

/// `services` 表一整行的可写列（新增 / 自模板添加共用；已归一化）。
pub struct ServiceWriteRow {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub enabled: i32,
    pub show_file_tree: i32,
    pub open_enabled: i32,
    pub open_port: i32,
    pub sort_index: i32,
    pub tool_commands: String,
    pub build_command: String,
    pub build_timeout_secs: i64,
    pub boot_enabled: i32,
    pub boot_order: i32,
    pub boot_check: String,
    pub boot_required: i32,
    pub boot_credential_mode: String,
    pub health_check: String,
    pub health_required: i32,
    pub crash_restart: i32,
}

/// 插入一条服务（列清单用 `SERVICE_COLUMNS` 单一来源）。
pub fn insert_service(conn: &Connection, r: &ServiceWriteRow) -> Result<(), String> {
    conn.execute(
        &format!(
            "INSERT INTO services ({}) VALUES ({})",
            super::SERVICE_COLUMNS,
            super::named_placeholders(super::SERVICE_COLUMNS),
        ),
        rusqlite::named_params! {
            ":id": r.id, ":project_id": r.project_id, ":name": r.name,
            ":command": r.command, ":cwd": r.cwd, ":watch_paths": r.watch_paths,
            ":watch_include": r.watch_include, ":watch_exclude": r.watch_exclude,
            ":env_vars": r.env_vars, ":restart_mode": r.restart_mode,
            ":enabled": r.enabled, ":show_file_tree": r.show_file_tree,
            ":open_enabled": r.open_enabled, ":open_port": r.open_port,
            ":sort_index": r.sort_index, ":tool_commands": r.tool_commands,
            ":build_command": r.build_command, ":build_timeout_secs": r.build_timeout_secs,
            ":boot_enabled": r.boot_enabled, ":boot_order": r.boot_order,
            ":boot_check": r.boot_check, ":boot_required": r.boot_required,
            ":boot_credential_mode": r.boot_credential_mode,
            ":health_check": r.health_check,
            ":health_required": r.health_required, ":crash_restart": r.crash_restart,
        },
    )
    .map(|_| ())
    .map_err(|e| format!("添加服务失败: {}", e))
}

/// `write_service_update` 需要读到的旧值（不传时保持原值的字段）。
pub struct ServiceUpdateOld {
    pub cwd: String,
    pub project_id: String,
    pub health_check: String,
    pub health_required: i32,
    pub crash_restart: i32,
    pub build_command: String,
    pub build_timeout_secs: i64,
}

/// 读更新前旧值；不存在/读失败 → 「查询服务失败」。
pub fn service_update_old(db: &Database, id: &str) -> Result<ServiceUpdateOld, String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT cwd, project_id, health_check, health_required, crash_restart, \
                    build_command, build_timeout_secs FROM services WHERE id=?1",
            [id],
            |r| {
                Ok(ServiceUpdateOld {
                    cwd: r.get("cwd")?,
                    project_id: r.get("project_id")?,
                    health_check: r.get("health_check")?,
                    health_required: r.get("health_required")?,
                    crash_restart: r.get("crash_restart")?,
                    build_command: r.get("build_command")?,
                    build_timeout_secs: r.get("build_timeout_secs")?,
                })
            },
        )
        .map_err(|e| format!("查询服务失败: {}", e))
    })
}

/// `UPDATE services` 的整组可更新列（与 `SERVICE_UPDATABLE_COLUMNS` 对齐）+ id。
pub struct ServiceUpdateRow {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub enabled: i32,
    pub show_file_tree: i32,
    pub open_enabled: i32,
    pub open_port: i32,
    pub tool_commands: String,
    pub build_command: String,
    pub build_timeout_secs: i64,
    pub boot_enabled: i32,
    pub boot_order: i32,
    pub boot_check: String,
    pub boot_required: i32,
    pub boot_credential_mode: String,
    pub health_check: String,
    pub health_required: i32,
    pub crash_restart: i32,
}

/// 按 `SERVICE_UPDATABLE_COLUMNS` 更新服务行；返回受影响行数（0 = 服务不存在）。
pub fn update_service_row(db: &Database, r: &ServiceUpdateRow) -> Result<usize, String> {
    db.with_conn(|conn| {
        conn.execute(
            &format!(
                "UPDATE services SET {} WHERE id=:id",
                super::named_assignments(super::SERVICE_UPDATABLE_COLUMNS),
            ),
            rusqlite::named_params! {
                ":name": r.name, ":command": r.command, ":cwd": r.cwd,
                ":watch_paths": r.watch_paths, ":watch_include": r.watch_include,
                ":watch_exclude": r.watch_exclude, ":env_vars": r.env_vars,
                ":restart_mode": r.restart_mode, ":enabled": r.enabled,
                ":show_file_tree": r.show_file_tree,
                ":open_enabled": r.open_enabled, ":open_port": r.open_port,
                ":tool_commands": r.tool_commands,
                ":build_command": r.build_command, ":build_timeout_secs": r.build_timeout_secs,
                ":boot_enabled": r.boot_enabled, ":boot_order": r.boot_order,
                ":boot_check": r.boot_check, ":boot_required": r.boot_required,
                ":boot_credential_mode": r.boot_credential_mode,
                ":health_check": r.health_check,
                ":health_required": r.health_required, ":crash_restart": r.crash_restart,
                ":id": r.id,
            },
        )
        .map_err(|e| format!("更新服务失败: {}", e))
    })
}

/// 删除服务行（进程停止、监听清理由命令层负责）。
pub fn delete_service(db: &Database, id: &str) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute("DELETE FROM services WHERE id=?1", [id])
            .map_err(|e| format!("删除服务失败: {}", e))?;
        Ok(())
    })
}

/// 按给定顺序重写项目内服务的 sort_index（只改属于该项目的 id；按实际写入条数连续编号）。
pub fn reorder_services(
    db: &Database,
    project_id: &str,
    ordered_ids: &[String],
) -> Result<(), String> {
    db.with_conn_mut(|conn| {
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启事务失败: {}", e))?;
        let mut stmt = tx
            .prepare("SELECT id FROM services WHERE project_id=?1")
            .map_err(|e| format!("查询服务失败: {}", e))?;
        let existing: std::collections::HashSet<String> = stmt
            .query_map([project_id], |r| r.get::<_, String>(0))
            .map_err(|e| format!("查询服务失败: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("查询服务失败: {}", e))?;
        drop(stmt);
        let mut next_index: i32 = 0;
        for id in ordered_ids.iter() {
            if !existing.contains(id) {
                continue;
            }
            tx.execute(
                "UPDATE services SET sort_index=?1 WHERE id=?2",
                rusqlite::params![next_index, id],
            )
            .map_err(|e| format!("更新服务排序失败: {}", e))?;
            next_index += 1;
        }
        tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
        Ok(())
    })
}

/// 删除服务前的查询：`(project_id, name)`；「没有这一行」→ `None`，
/// **查询本身失败必须上报**（原实现 `.ok()` 会把故障当不存在，跳过后续监听清理）。
pub fn service_project_and_name(
    db: &Database,
    id: &str,
) -> Result<Option<(String, String)>, String> {
    db.with_conn(|conn| {
        match conn.query_row(
            "SELECT project_id, name FROM services WHERE id=?1",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        ) {
            Ok((pid, name)) => Ok(Some((pid, name))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(format!("查询服务所属项目失败: {}", e)),
        }
    })
}

/// 只改 restart_mode；0 行受影响 → 「服务不存在」。
pub fn set_service_restart_mode(db: &Database, service_id: &str, mode: i32) -> Result<(), String> {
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

/// 只改 show_file_tree；0 行受影响 → 「服务不存在」。
pub fn set_service_show_file_tree(db: &Database, service_id: &str, show: bool) -> Result<(), String> {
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

/// 只改 open_enabled/open_port（含项目内端口唯一性校验）。
pub fn set_service_open_settings(
    db: &Database,
    service_id: &str,
    enabled: bool,
    port: i32,
) -> Result<(), String> {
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
        ensure_open_port_unique(conn, &project_id, enabled, port, Some(service_id))?;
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

// ─── 服务模板 ───────────────────────────────────────────────

/// 全部服务模板（按 sort_index, name 排序）。
pub fn list_service_templates(db: &Database) -> Result<Vec<ServiceTemplate>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, open_tool_id, crash_restart, created_at
                 FROM service_templates ORDER BY sort_index, name",
            )
            .map_err(|e| format!("查询模板失败: {}", e))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ServiceTemplate {
                    // 按列名取值（不是下标）：SELECT 列表换序不会静默错列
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
                })
            })
            .map_err(|e| format!("查询模板失败: {}", e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("查询模板失败: {}", e))
    })
}

/// 把服务保存为模板（值拷贝 + 当前绑定的打开工具；固定 sort_index=0；回读 created_at）。
pub fn save_service_as_template(db: &Database, service_id: &str) -> Result<ServiceTemplate, String> {
    db.with_conn(|conn| {
        let t = conn
            .query_row(
                "SELECT name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, crash_restart
                 FROM services WHERE id=?1",
                [service_id],
                |row| {
                    Ok((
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
                    ))
                },
            )
            .map_err(|e| format!("服务不存在: {}", e))?;
        let (
            name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars,
            restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands,
            build_command, build_timeout_secs, crash_restart,
        ) = t;
        // 模板随服务带走当前绑定的打开工具（从模板添加服务时复制为新服务绑定）
        let open_tool_id: String = conn
            .query_row(
                "SELECT tool_id FROM service_open_tools WHERE service_id=?1",
                [service_id],
                |r| r.get("tool_id"),
            )
            .unwrap_or_default();

        let id = uuid::Uuid::new_v4().to_string();
        let en = if enabled { 1 } else { 0 };
        let sft = if show_file_tree { 1 } else { 0 };
        conn.execute(
            &format!(
                "INSERT INTO service_templates ({}) VALUES ({})",
                super::SERVICE_TEMPLATE_COLUMNS,
                super::named_placeholders(super::SERVICE_TEMPLATE_COLUMNS),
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
        )
        .map_err(|e| format!("保存模板失败: {}", e))?;
        // 回读真实创建时间（原实现返回空串，与查询接口的返回不一致）
        let created_at: String = conn
            .query_row(
                "SELECT created_at FROM service_templates WHERE id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap_or_default();
        Ok(ServiceTemplate {
            id,
            name,
            command,
            cwd,
            watch_paths,
            watch_include,
            watch_exclude,
            env_vars,
            restart_mode,
            enabled,
            show_file_tree,
            open_enabled,
            open_port,
            tool_commands,
            build_command,
            build_timeout_secs,
            open_tool_id,
            crash_restart,
            created_at,
        })
    })
}

/// 模板「可执行内容」指纹：用于 MCP 确认期间检测模板是否被并发修改（TOCTOU）。
/// 覆盖整行（SELECT *），确认前取一次、确认后再取一次，不一致就拒绝执行。
pub fn template_fingerprint(db: &Database, template_id: &str) -> Result<String, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT * FROM service_templates WHERE id=?1")
            .map_err(|e| format!("查询模板失败: {}", e))?;
        let cols: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut rows = stmt
            .query([template_id])
            .map_err(|e| format!("查询模板失败: {}", e))?;
        let Some(row) = rows.next().map_err(|e| format!("查询模板失败: {}", e))? else {
            return Err("模板不存在".into());
        };
        let mut out = String::new();
        for (i, c) in cols.iter().enumerate() {
            let v = row.get_ref(i).map_err(|e| format!("读取模板字段失败: {}", e))?;
            out.push_str(&format!("{}={:?}|", c, v));
        }
        Ok(out)
    })
}

/// 从模板添加服务时读到的模板行（已校验前）。
pub struct TemplateApplyRow {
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
    pub open_enabled: bool,
    pub open_port: i32,
    pub tool_commands: String,
    pub build_command: String,
    pub build_timeout_secs: i64,
    pub open_tool_id: String,
    pub crash_restart: bool,
}

/// 读模板行（给「从模板添加服务」用）；不存在/读失败 → 「模板不存在」。
pub fn template_for_apply(db: &Database, template_id: &str) -> Result<TemplateApplyRow, String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT name, command, cwd, watch_paths, watch_include, watch_exclude, env_vars, restart_mode, enabled, show_file_tree, open_enabled, open_port, tool_commands, build_command, build_timeout_secs, open_tool_id, crash_restart
             FROM service_templates WHERE id=?1",
            [template_id],
            |row| {
                Ok(TemplateApplyRow {
                    name: row.get::<_, String>("name")?,
                    command: row.get::<_, String>("command")?,
                    cwd: row.get::<_, String>("cwd")?,
                    watch_paths: row.get::<_, String>("watch_paths")?,
                    watch_include: row.get::<_, String>("watch_include")?,
                    watch_exclude: row.get::<_, String>("watch_exclude")?,
                    env_vars: row.get::<_, String>("env_vars")?,
                    restart_mode: row.get::<_, i32>("restart_mode")?,
                    enabled: row.get::<_, bool>("enabled")?,
                    show_file_tree: row.get::<_, bool>("show_file_tree")?,
                    open_enabled: row.get::<_, bool>("open_enabled")?,
                    open_port: row.get::<_, i32>("open_port")?,
                    tool_commands: row.get::<_, String>("tool_commands")?,
                    build_command: row.get::<_, String>("build_command")?,
                    build_timeout_secs: row.get::<_, i64>("build_timeout_secs")?,
                    open_tool_id: row.get::<_, String>("open_tool_id")?,
                    crash_restart: row.get::<_, i32>("crash_restart")? != 0,
                })
            },
        )
        .map_err(|e| format!("模板不存在: {}", e))
    })
}

/// 自模板添加服务的数据库事务：校验项目存在 + 端口唯一 + 排序 + 插入服务 + 复制工具绑定。
///
/// 返回新建的 `Service`。`tool_commands` 由调用方先做「按 cwd 预填」归一。
pub fn insert_service_from_template(
    db: &Database,
    project_id: &str,
    t: &TemplateApplyRow,
    tool_commands: &str,
) -> Result<Service, String> {
    db.with_conn_mut(|conn| {
        // 事务包裹：服务行 + 打开工具绑定必须原子写入——绑定插入失败（外键等）
        // 若留下已建服务，用户看到的是"服务加进来了但工具绑定丢了"的半成品
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启事务失败: {}", e))?;
        if !project_exists(&tx, project_id)? {
            return Err("所属项目不存在".into());
        }
        ensure_open_port_unique(&tx, project_id, t.open_enabled, t.open_port, None)?;
        let id = uuid::Uuid::new_v4().to_string();
        let max_sort = max_service_sort_index(&tx, project_id)?;
        let en = if t.enabled { 1 } else { 0 };
        let sft = if t.show_file_tree { 1 } else { 0 };
        let row = ServiceWriteRow {
            id: id.clone(),
            project_id: project_id.to_string(),
            name: t.name.clone(),
            command: t.command.clone(),
            cwd: t.cwd.clone(),
            watch_paths: t.watch_paths.clone(),
            watch_include: t.watch_include.clone(),
            watch_exclude: t.watch_exclude.clone(),
            env_vars: t.env_vars.clone(),
            restart_mode: t.restart_mode,
            enabled: en,
            show_file_tree: sft,
            open_enabled: if t.open_enabled { 1 } else { 0 },
            open_port: t.open_port,
            sort_index: max_sort + 1,
            tool_commands: tool_commands.to_string(),
            // 重启前构建随模板复制（与启动命令配套）
            build_command: t.build_command.clone(),
            build_timeout_secs: t.build_timeout_secs,
            // 模板不携带开机启动：从模板添加的服务默认不参与登录前启动
            boot_enabled: 0,
            boot_order: 0,
            boot_check: String::new(),
            boot_required: 0,
            boot_credential_mode: "s4u".to_string(),
            // 模板暂不携带就绪检查；新服务从"进程存活即就绪"开始
            health_check: String::new(),
            health_required: 1,
            crash_restart: if t.crash_restart { 1 } else { 0 },
        };
        insert_service(&tx, &row)?;
        // 模板携带的默认打开工具 → 复制为新服务的绑定（工具已被删除时跳过，避免外键失败）
        if !t.open_tool_id.is_empty() {
            let tool_exists: bool = tx
                .query_row(
                    "SELECT COUNT(*) > 0 FROM open_tools WHERE id=?1",
                    [&t.open_tool_id],
                    |r| r.get(0),
                )
                .map_err(|e| format!("校验打开工具失败: {}", e))?;
            if tool_exists {
                tx.execute(
                    "INSERT OR REPLACE INTO service_open_tools (service_id, tool_id) VALUES (?1,?2)",
                    rusqlite::params![id, t.open_tool_id],
                )
                .map_err(|e| format!("复制模板打开工具失败: {}", e))?;
            }
        }
        tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
        Ok(Service {
            id,
            project_id: project_id.to_string(),
            name: t.name.clone(),
            command: t.command.clone(),
            cwd: t.cwd.clone(),
            watch_paths: t.watch_paths.clone(),
            watch_include: t.watch_include.clone(),
            watch_exclude: t.watch_exclude.clone(),
            env_vars: t.env_vars.clone(),
            restart_mode: t.restart_mode,
            enabled: t.enabled,
            show_file_tree: t.show_file_tree,
            open_enabled: t.open_enabled,
            open_port: t.open_port,
            sort_index: max_sort + 1,
            tool_commands: tool_commands.to_string(),
            build_command: t.build_command.clone(),
            build_timeout_secs: t.build_timeout_secs,
            boot_enabled: false,
            boot_order: 0,
            boot_check: String::new(),
            boot_required: false,
            boot_credential_mode: "s4u".into(),
            health_check: String::new(),
            health_required: true,
            crash_restart: t.crash_restart,
        })
    })
}

/// 重排模板顺序（只改存在 id，按 ordered_ids 的下标写 sort_index）。
pub fn reorder_service_templates(db: &Database, ordered_ids: &[String]) -> Result<(), String> {
    db.with_conn_mut(|conn| {
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启事务失败: {}", e))?;
        let mut stmt = tx
            .prepare("SELECT id FROM service_templates")
            .map_err(|e| format!("查询模板失败: {}", e))?;
        let existing: std::collections::HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("查询模板失败: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("查询模板失败: {}", e))?;
        drop(stmt);
        for (i, id) in ordered_ids.iter().enumerate() {
            if !existing.contains(id) {
                continue;
            }
            tx.execute(
                "UPDATE service_templates SET sort_index=?1 WHERE id=?2",
                rusqlite::params![i as i32, id],
            )
            .map_err(|e| format!("更新模板排序失败: {}", e))?;
        }
        tx.commit().map_err(|e| format!("提交事务失败: {}", e))?;
        Ok(())
    })
}

/// 删除服务模板（模板当前引用它的服务绑定不受影响——service_templates 独立表）。
pub fn delete_service_template(db: &Database, id: &str) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute("DELETE FROM service_templates WHERE id=?1", [id])
            .map_err(|e| format!("删除模板失败: {}", e))?;
        Ok(())
    })
}

/// 模板更新前的旧值：`(crash_restart, build_command, build_timeout_secs)`；不存在 → 「模板不存在」。
pub fn template_update_old(db: &Database, id: &str) -> Result<(i32, String, i64), String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT crash_restart, build_command, build_timeout_secs FROM service_templates WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| "模板不存在".to_string())
    })
}

/// 模板整行更新（除 id / sort_index / created_at 外的全部可写列）。
pub struct TemplateUpdateRow {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub enabled: i32,
    pub show_file_tree: i32,
    pub open_enabled: i32,
    pub open_port: i32,
    pub tool_commands: String,
    pub open_tool_id: String,
    pub crash_restart: i32,
    pub build_command: String,
    pub build_timeout_secs: i64,
}

/// 更新模板行；返回受影响行数（0 = 模板不存在）。
pub fn update_service_template_row(
    db: &Database,
    r: &TemplateUpdateRow,
) -> Result<usize, String> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE service_templates SET name=?1, command=?2, cwd=?3, watch_paths=?4, watch_include=?5, watch_exclude=?6, env_vars=?7, restart_mode=?8, enabled=?9, show_file_tree=?10, tool_commands=?11, open_tool_id=?13, open_enabled=?14, open_port=?15, crash_restart=?16, build_command=?17, build_timeout_secs=?18 WHERE id=?12",
            rusqlite::params![
                r.name, r.command, r.cwd, r.watch_paths, r.watch_include, r.watch_exclude,
                r.env_vars, r.restart_mode, r.enabled, r.show_file_tree, r.tool_commands, r.id,
                r.open_tool_id, r.open_enabled, r.open_port, r.crash_restart, r.build_command,
                r.build_timeout_secs
            ],
        )
        .map_err(|e| format!("更新模板失败: {}", e))
    })
}

/// 新建模板时插入的行（sort_index 由调用方先取 `next_template_sort_index`）。
pub struct TemplateCreateRow {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub env_vars: String,
    pub restart_mode: i32,
    pub enabled: i32,
    pub show_file_tree: i32,
    pub open_enabled: i32,
    pub open_port: i32,
    pub sort_index: i32,
    pub tool_commands: String,
    pub build_command: String,
    pub build_timeout_secs: i64,
    pub open_tool_id: String,
    pub crash_restart: i32,
}

/// 插入一条新模板（错误前缀按原命令层「新建模板失败」）。
pub fn insert_service_template(conn: &Connection, r: &TemplateCreateRow) -> Result<(), String> {
    conn.execute(
        &format!(
            "INSERT INTO service_templates ({}) VALUES ({})",
            super::SERVICE_TEMPLATE_COLUMNS,
            super::named_placeholders(super::SERVICE_TEMPLATE_COLUMNS),
        ),
        rusqlite::named_params! {
            ":id": r.id, ":name": r.name, ":command": r.command, ":cwd": r.cwd,
            ":watch_paths": r.watch_paths, ":watch_include": r.watch_include,
            ":watch_exclude": r.watch_exclude, ":env_vars": r.env_vars,
            ":restart_mode": r.restart_mode, ":enabled": r.enabled,
            ":show_file_tree": r.show_file_tree, ":open_enabled": r.open_enabled,
            ":open_port": r.open_port, ":sort_index": r.sort_index,
            ":tool_commands": r.tool_commands, ":build_command": r.build_command,
            ":build_timeout_secs": r.build_timeout_secs, ":open_tool_id": r.open_tool_id,
            ":crash_restart": r.crash_restart,
        },
    )
    .map(|_| ())
    .map_err(|e| format!("新建模板失败: {}", e))
}

/// 回读模板创建时间（读不到 → 空串，与原实现一致）。
pub fn template_created_at(conn: &Connection, id: &str) -> String {
    conn.query_row(
        "SELECT created_at FROM service_templates WHERE id=?1",
        [id],
        |r| r.get(0),
    )
    .unwrap_or_default()
}
