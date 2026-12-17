//! 外部打开工具（`open_tools` / `service_open_tools`）的仓储（数据库访问层第十批）。
//!
//! 从 `commands/tools.rs` 迁出全部 15 处 SQL：工具列表 / 保存 / 引用统计 / 删除（事务清模板引用）/
//! 服务绑定与解绑 / 按项目列绑定 / 打开服务所需的两段查询 / 绑定工具展示 / 工具识别查重与批量写入。
//! 可执行文件启动、参数模板渲染、识别扫描等逻辑仍在 `commands/tools.rs`。

use super::Database;
use crate::models::{OpenTool, ServiceOpenToolBinding};

fn row_to_open_tool(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenTool> {
    Ok(OpenTool {
        id: row.get("id")?,
        name: row.get("name")?,
        command: row.get("command")?,
        executable: row.get("executable")?,
        args: row.get("args")?,
    })
}

/// 工具列表（rowid 序 = 添加顺序）。
pub fn list_open_tools(db: &Database) -> Result<Vec<OpenTool>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT id, name, command, executable, args FROM open_tools ORDER BY rowid")
            .map_err(|e| format!("查询打开工具失败: {}", e))?;
        let rows = stmt
            .query_map([], row_to_open_tool)
            .map_err(|e| format!("查询打开工具失败: {}", e))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("解析打开工具失败: {}", e))?);
        }
        Ok(out)
    })
}

/// 更新工具（保存即升级：清空历史 command 字段）；返回受影响行数（0 = 不存在）。
pub fn update_open_tool(
    db: &Database,
    id: &str,
    name: &str,
    executable: &str,
    args: &str,
) -> Result<usize, String> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE open_tools SET name=?1, command='', executable=?2, args=?3 WHERE id=?4",
            rusqlite::params![name, executable, args, id],
        )
        .map_err(|e| format!("更新打开工具失败: {}", e))
    })
}

/// 新增工具（command 旧字段留空）。
pub fn insert_open_tool(
    db: &Database,
    id: &str,
    name: &str,
    executable: &str,
    args: &str,
) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO open_tools (id, name, command, executable, args) VALUES (?1,?2,'',?3,?4)",
            rusqlite::params![id, name, executable, args],
        )
        .map(|_| ())
        .map_err(|e| format!("添加打开工具失败: {}", e))
    })
}

/// 某个打开工具的引用：`(项目名 / 服务名 列表, 引用它的模板名列表)`。
pub fn open_tool_usage(
    db: &Database,
    id: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT p.name, s.name FROM service_open_tools b \
                 JOIN services s ON s.id = b.service_id \
                 JOIN projects p ON p.id = s.project_id \
                 WHERE b.tool_id = ?1 ORDER BY p.name, s.name",
            )
            .map_err(|e| format!("查询工具绑定失败: {}", e))?;
        let services: Vec<String> = stmt
            .query_map([id], |row| {
                Ok(format!("{} / {}", row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("查询工具绑定失败: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("查询工具绑定失败: {}", e))?;
        drop(stmt);
        let mut stmt = conn
            .prepare("SELECT name FROM service_templates WHERE open_tool_id=?1 ORDER BY name")
            .map_err(|e| format!("查询模板引用失败: {}", e))?;
        let templates: Vec<String> = stmt
            .query_map([id], |row| row.get::<_, String>(0))
            .map_err(|e| format!("查询模板引用失败: {}", e))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("查询模板引用失败: {}", e))?;
        Ok((services, templates))
    })
}

/// 删除工具：删除 open_tools 行 + 清空模板上对它的引用（单事务；绑定由外键级联清）。
pub fn delete_open_tool(db: &Database, id: &str) -> Result<(), String> {
    db.with_transaction(|tx| {
        // 两条语句必须原子：工具已删、模板引用清理失败会留下指向不存在 id 的悬空引用，
        // 而 service_templates.open_tool_id 没有外键兜底。
        tx.execute("DELETE FROM open_tools WHERE id=?1", [id])
            .map_err(|e| format!("删除打开工具失败: {}", e))?;
        tx.execute(
            "UPDATE service_templates SET open_tool_id='' WHERE open_tool_id=?1",
            [id],
        )
        .map_err(|e| format!("清理模板工具引用失败: {}", e))?;
        Ok(())
    })
}

/// 绑定/解绑服务与打开工具（`tool_id` 为 None → 解绑）。
pub fn set_service_open_tool(
    db: &Database,
    service_id: &str,
    tool_id: Option<&str>,
) -> Result<(), String> {
    db.with_conn(|conn| {
        match tool_id {
            Some(tid) => {
                conn.execute(
                    "INSERT OR REPLACE INTO service_open_tools (service_id, tool_id) VALUES (?1,?2)",
                    rusqlite::params![service_id, tid],
                )
                .map_err(|e| format!("绑定打开工具失败: {}", e))?;
            }
            None => {
                conn.execute(
                    "DELETE FROM service_open_tools WHERE service_id=?1",
                    [service_id],
                )
                .map_err(|e| format!("解除打开工具绑定失败: {}", e))?;
            }
        }
        Ok(())
    })
}

/// 项目下所有已绑定的服务 → 工具映射。
///
/// **`AS service_id` 这个别名不是装饰**：SQLite 对 `s.id` 给出的结果列名是短名 `id`，
/// 于是按列名取值的 `row.get("service_id")` 会返回 `InvalidColumnName`。**改这条 SQL 时
/// 别把别名删掉**，回归测试会立刻红。
pub fn list_bindings_for_project(
    db: &Database,
    project_id: &str,
) -> Result<Vec<ServiceOpenToolBinding>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT s.id AS service_id, b.tool_id FROM service_open_tools b JOIN services s ON s.id = b.service_id WHERE s.project_id=?1",
            )
            .map_err(|e| format!("查询服务工具绑定失败: {}", e))?;
        let rows = stmt
            .query_map([project_id], |row| {
                Ok(ServiceOpenToolBinding {
                    service_id: row.get("service_id")?,
                    tool_id: row.get("tool_id")?,
                })
            })
            .map_err(|e| format!("查询服务工具绑定失败: {}", e))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("解析服务工具绑定失败: {}", e))?);
        }
        Ok(out)
    })
}

/// 打开服务所需的第一段：`(服务名, 工作目录, 绑定的工具 id)`。服务不存在 → 报「服务不存在」。
pub fn service_open_target(
    db: &Database,
    service_id: &str,
) -> Result<(String, String, Option<String>), String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT s.name, s.cwd, b.tool_id FROM services s LEFT JOIN service_open_tools b ON b.service_id = s.id WHERE s.id=?1",
            [service_id],
            |r| {
                Ok((
                    r.get::<_, String>("name")?,
                    r.get::<_, String>("cwd")?,
                    r.get::<_, Option<String>>("tool_id")?,
                ))
            },
        )
        .map_err(|e| format!("服务不存在: {}", e))
    })
}

/// 打开服务的第二段：`(name, command, executable, args)`。不存在 → 报「打开工具不存在或已被删除」。
pub fn open_tool_row(
    db: &Database,
    id: &str,
) -> Result<(String, String, String, String), String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT name, command, executable, args FROM open_tools WHERE id=?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>("name")?,
                    r.get::<_, String>("command")?,
                    r.get::<_, String>("executable")?,
                    r.get::<_, String>("args")?,
                ))
            },
        )
        .map_err(|e| format!("打开工具不存在或已被删除: {}", e))
    })
}

/// MCP 确认框用：服务绑定的外部工具（名称、可执行文件、参数）。
pub fn open_tool_for_service(
    db: &Database,
    service_id: &str,
) -> Option<(String, String, String)> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT t.name, t.executable, t.args FROM service_open_tools b \
             JOIN open_tools t ON t.id = b.tool_id WHERE b.service_id=?1",
            [service_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .map_err(|e| format!("查询服务绑定的打开工具失败: {}", e))
    })
    .ok()
}

/// 工具识别查重：现有的 (name, executable) 列表。
pub fn open_tool_names_and_paths(db: &Database) -> Result<Vec<(String, String)>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT name, executable FROM open_tools")
            .map_err(|e| format!("查询打开工具失败: {}", e))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| format!("查询打开工具失败: {}", e))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("解析打开工具失败: {}", e))?);
        }
        Ok(out)
    })
}

/// 批量写入识别到的工具（单事务）：`rows` = (id, name, executable)。
pub fn insert_detected_tools(
    db: &Database,
    rows: &[(String, String, String)],
) -> Result<(), String> {
    db.with_conn_mut(|conn| {
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启事务失败: {}", e))?;
        for (id, name, executable) in rows {
            // Windows Terminal 的目录参数必须用 -d；其他工具接受“路径作为最后一个参数”
            let args = if name == "Windows Terminal" { "-d {path}" } else { "" };
            tx.execute(
                "INSERT INTO open_tools (id, name, command, executable, args) VALUES (?1,?2,'',?3,?4)",
                rusqlite::params![id, name, executable, args],
            )
            .map_err(|e| format!("添加识别到的工具「{}」失败: {}", name, e))?;
        }
        tx.commit()
            .map_err(|e| format!("提交工具识别结果失败: {}", e))
    })
}

/// 打开工具展示三元组（name, executable, args）——确认框要告诉用户将启动哪个程序。
pub fn open_tool_display(db: &Database, id: &str) -> Option<(String, String, String)> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT name, executable, args FROM open_tools WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| format!("查询打开工具失败: {}", e))
    })
    .ok()
}
