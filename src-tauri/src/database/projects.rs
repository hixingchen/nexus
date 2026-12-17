//! 项目（`projects`）仓储 + 复制项目事务（数据库访问层第七批）。
//!
//! 从 `commands/project.rs` 迁出全部 SQL：列表 / 详情（含服务）/ 新建 / 更新 / 删除 /
//! 收藏切换 / 复制（项目 + 全部服务 + 打开工具绑定，整段一个事务）。
//! 路径白名单校验（`ensure_config_dir_allowed`）等命令层校验仍留在 `commands/project.rs`。

use super::Database;
use crate::models::Project;
use rusqlite::Connection;

/// 复制项目时名称重试上限
const MAX_DUPLICATE_NAME_ATTEMPTS: u32 = 1000;

/// 项目查询失败 → 对界面说的话。
///
/// 只有"确实没有这一行"才是项目不存在；IO/锁/损坏等瞬时错误必须保留原文。
/// 前端曾用 `msg.includes('项目不存在')` 判断"项目已删除"并落库清空选中项目，
/// 把所有 DB 错误都映射成这句话等于让一次瞬时故障永久改配置。
pub fn project_lookup_error(e: rusqlite::Error) -> String {
    match e {
        rusqlite::Error::QueryReturnedNoRows => "项目不存在".into(),
        other => format!("读取项目失败: {}", other),
    }
}

fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get("id")?,
        name: row.get("name")?,
        path: row.get("path")?,
        pinned: row.get::<_, i32>("pinned")? != 0,
        sort_index: row.get("sort_index")?,
    })
}

fn find_project_conn(conn: &Connection, id: &str) -> rusqlite::Result<Project> {
    conn.query_row(
        "SELECT id, name, path, pinned, sort_index FROM projects WHERE id=?1",
        [id],
        row_to_project,
    )
}

/// 获取所有项目（不含服务详情，列表用；收藏优先、再按 sort_index）。
pub fn list_projects(db: &Database) -> Result<Vec<Project>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, path, pinned, sort_index FROM projects ORDER BY pinned DESC, sort_index",
            )
            .map_err(|e| format!("查询项目列表失败: {}", e))?;
        let rows = stmt
            .query_map([], row_to_project)
            .map_err(|e| format!("读取项目数据失败: {}", e))?;
        let mut projects = Vec::new();
        for r in rows {
            projects.push(r.map_err(|e| format!("解析项目数据失败: {}", e))?);
        }
        Ok(projects)
    })
}

/// 项目详情：项目行 + 它名下的全部服务（同一把连接锁内取，快照一致）。
pub fn project_detail(
    db: &Database,
    project_id: &str,
) -> Result<(Project, Vec<crate::models::Service>), String> {
    db.with_conn(|conn| {
        let project = find_project_conn(conn, project_id).map_err(project_lookup_error)?;
        let services = super::query_services_by_project(conn, project_id)?;
        Ok((project, services))
    })
}

/// 新建项目：重名校验 + 插到最前（sort_index = 当前最小值 - 1）。
///
/// 新项目插到**最前**而不是追加末尾：项目列表没有拖拽排序（只有收藏），sort_index 实际
/// 就是"添加顺序"，最新添加的正是刚要用那个；服务列表可拖动排序，所以那边保持追加末尾。
pub fn add_project(db: &Database, name: &str, path: &str) -> Result<Project, String> {
    db.with_conn(|conn| {
        // 查重失败（DB 错误）不能当作"不存在"：那会放进一个重名项目
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM projects WHERE name=?1",
                [name.trim()],
                |r| r.get(0),
            )
            .map_err(|e| format!("查询项目名是否重复失败: {}", e))?;
        if exists {
            return Err(format!("项目「{}」已存在", name.trim()));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let min_sort: i32 = conn
            .query_row(
                "SELECT COALESCE(MIN(sort_index), 1) FROM projects",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("查询项目排序失败: {}", e))?;
        conn.execute(
            "INSERT INTO projects (id, name, path, pinned, sort_index) VALUES (?1,?2,?3,0,?4)",
            rusqlite::params![id, name.trim(), path, min_sort - 1],
        )
        .map_err(|e| format!("创建项目失败: {}", e))?;
        Ok(Project {
            id,
            name: name.trim().to_string(),
            path: path.to_string(),
            pinned: false,
            sort_index: min_sort - 1,
        })
    })
}

/// 更新项目名/路径（同名查重排除自身）；`name` 由调用方 trim 后传入。
pub fn update_project(
    db: &Database,
    id: &str,
    name: &str,
    path: &str,
) -> Result<(), String> {
    db.with_conn(|conn| {
        // 同名查重失败必须上报，不能静默按"无重名"继续写
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM projects WHERE name=?1 AND id!=?2",
                rusqlite::params![name, id],
                |r| r.get(0),
            )
            .map_err(|e| format!("查询项目名是否重复失败: {}", e))?;
        if exists {
            return Err(format!("项目「{}」已存在", name));
        }
        let affected = conn
            .execute(
                "UPDATE projects SET name=?1, path=?2 WHERE id=?3",
                rusqlite::params![name, path, id],
            )
            .map_err(|e| format!("更新项目失败: {}", e))?;
        if affected == 0 {
            return Err("项目不存在".into());
        }
        Ok(())
    })
}

/// 删除项目行（服务靠外键级联删除；进程/监听的清理由命令层负责）。
pub fn delete_project(db: &Database, id: &str) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute("DELETE FROM projects WHERE id=?1", [id])
            .map_err(|e| format!("删除项目失败: {}", e))?;
        Ok(())
    })
}

/// 切换项目收藏状态；返回切换后的值。取消收藏不改变 sort_index。
pub fn toggle_pin(db: &Database, id: &str) -> Result<bool, String> {
    db.with_conn(|conn| {
        let current: bool = conn
            .query_row("SELECT pinned FROM projects WHERE id=?1", [id], |r| {
                r.get::<_, i32>(0)
            })
            .map_err(project_lookup_error)?
            != 0;
        let new_val = if current { 0 } else { 1 };
        conn.execute(
            "UPDATE projects SET pinned=?1 WHERE id=?2",
            rusqlite::params![new_val, id],
        )
        .map_err(|e| format!("更新项目收藏状态失败: {}", e))?;
        Ok(!current)
    })
}

/// 复制项目（含全部服务配置 + 打开工具绑定）；整段一个事务。
///
/// 复制项目**不复制开机启动**（两个项目会启动同一套服务、抢同一个端口）——这是唯一例外。
pub fn duplicate_project(db: &Database, id: &str) -> Result<Project, String> {
    db.with_conn_mut(|conn| {
        // 事务包裹：项目 + 全部服务是原子写入——中途失败（磁盘满等）自动回滚，
        // 不会留下「项目已建、服务残缺」的半复制状态
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启事务失败: {}", e))?;
        let src = tx
            .query_row(
                "SELECT id, name, path, pinned, sort_index FROM projects WHERE id=?1",
                [id],
                row_to_project,
            )
            .map_err(project_lookup_error)?;

        let services = super::query_services_by_project(&tx, id)?;

        let mut new_name = format!("{}_copy", src.name.trim());
        let mut n: u32 = 2;
        while n <= MAX_DUPLICATE_NAME_ATTEMPTS {
            let exists: bool = tx
                .query_row(
                    "SELECT COUNT(*) > 0 FROM projects WHERE name=?1",
                    [&new_name],
                    |r| r.get(0),
                )
                .map_err(|e| format!("查询项目名是否重复失败: {}", e))?;
            if !exists {
                break;
            }
            new_name = format!("{}_copy{}", src.name.trim(), n);
            n += 1;
        }
        if n > MAX_DUPLICATE_NAME_ATTEMPTS {
            return Err("无法生成唯一项目名".into());
        }

        let new_id = uuid::Uuid::new_v4().to_string();
        // 副本同样插到最前：它是"刚建的项目"，理由见 `add_project`
        let min_sort: i32 = tx
            .query_row(
                "SELECT COALESCE(MIN(sort_index), 1) FROM projects",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("查询项目排序失败: {}", e))?;
        tx.execute(
            "INSERT INTO projects (id, name, path, pinned, sort_index) VALUES (?1,?2,?3,0,?4)",
            rusqlite::params![new_id, new_name, src.path, min_sort - 1],
        )
        .map_err(|e| format!("创建复制项目失败: {}", e))?;

        for svc in &services {
            let svc_id = uuid::Uuid::new_v4().to_string();
            let en = if svc.enabled { 1 } else { 0 };
            let sft = if svc.show_file_tree { 1 } else { 0 };
            let oe = if svc.open_enabled { 1 } else { 0 };
            tx.execute(
                &format!(
                    "INSERT INTO services ({}) VALUES ({})",
                    super::SERVICE_COLUMNS,
                    super::named_placeholders(super::SERVICE_COLUMNS),
                ),
                rusqlite::named_params! {
                    ":id": svc_id, ":project_id": new_id, ":name": svc.name,
                    ":command": svc.command, ":cwd": svc.cwd, ":watch_paths": svc.watch_paths,
                    ":watch_include": svc.watch_include, ":watch_exclude": svc.watch_exclude,
                    ":env_vars": svc.env_vars, ":restart_mode": svc.restart_mode,
                    ":enabled": en, ":show_file_tree": sft, ":sort_index": svc.sort_index,
                    ":open_enabled": oe, ":open_port": svc.open_port,
                    ":tool_commands": svc.tool_commands,
                    // 重启前构建随服务配置一起复制（否则副本改代码后不会重新构建）
                    ":build_command": svc.build_command,
                    ":build_timeout_secs": svc.build_timeout_secs,
                    // 复制项目**不复制开机启动**：两个项目会启动同一套服务/抢同一个端口。
                    // 这是唯一的例外，见 test_duplicate_project_copies_every_service_column
                    ":boot_enabled": 0, ":boot_order": 0, ":boot_check": "", ":boot_required": 0,
                    ":boot_credential_mode": "s4u",
                    ":health_check": svc.health_check,
                    // 阻断开关是服务自身行为，随服务一起复制（与开机启动不同）
                    ":health_required": if svc.health_required { 1 } else { 0 },
                    // 崩溃自动重启是服务自身行为，随服务一起复制（与开机启动不同）
                    ":crash_restart": if svc.crash_restart { 1 } else { 0 },
                },
            )
            .map_err(|e| format!("复制服务配置失败: {}", e))?;
            // 打开工具绑定随服务一起复制：service_open_tools 以 service_id 为主键，
            // 用 INSERT...SELECT 直接换主键（原服务没有绑定时插入 0 行，无需先查）
            tx.execute(
                "INSERT OR REPLACE INTO service_open_tools (service_id, tool_id)
                 SELECT ?1, tool_id FROM service_open_tools WHERE service_id=?2",
                rusqlite::params![svc_id, svc.id],
            )
            .map_err(|e| format!("复制服务打开工具绑定失败: {}", e))?;
        }
        tx.commit()
            .map_err(|e| format!("提交复制项目事务失败: {}", e))?;

        Ok(Project {
            id: new_id,
            name: new_name,
            path: src.path,
            pinned: false,
            sort_index: min_sort - 1,
        })
    })
}

/// 项目路径（按 id）；不存在/读失败 → None。
pub fn project_path(db: &Database, id: &str) -> Option<String> {
    db.with_conn(|conn| {
        conn.query_row("SELECT path FROM projects WHERE id=?1", [id], |r| r.get(0))
            .map_err(|e| format!("查询项目路径失败: {}", e))
    })
    .ok()
}
