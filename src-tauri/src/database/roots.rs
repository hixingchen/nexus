//! 白名单根路径的只读查询（数据库访问层第四批）。
//!
//! 从 `commands/paths.rs` 迁出「项目目录 ∪ 服务/模板工作目录」这条 UNION 查询。
//! 该集合是路径白名单的历史授权来源（安全关键），故单独放在 database 层并有连接版，
//! 供已持锁的事务（模板导入）直接调用。

use rusqlite::Connection;

/// 库中登记的「项目目录 ∪ 服务/模板工作目录」原始字符串（去空）。按原样返回、不 canonicalize。
pub fn allowed_root_paths(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT path FROM projects \
             UNION SELECT cwd FROM services UNION SELECT cwd FROM service_templates",
        )
        .map_err(|e| format!("查询可访问目录失败: {}", e))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| format!("读取可访问目录失败: {}", e))?;
    let mut out: Vec<String> = Vec::new();
    for r in rows {
        let dir = r.map_err(|e| format!("解析可访问目录失败: {}", e))?;
        if !dir.trim().is_empty() {
            out.push(dir);
        }
    }
    Ok(out)
}
