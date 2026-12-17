//! 布局 KV 表（`layout`）的仓储操作（数据库访问层第三批）。
//!
//! 从 `commands/layout.rs` 迁出全部 SQL：读单键、批量保存（单事务）、读全部、
//! 「恢复默认布局」（删除除保留键外的行）。命令层只保留 Tauri 命令与 `KEEP_ON_RESET` 清单。

use super::Database;
use rusqlite::Connection;
use std::collections::HashMap;

/// 读一个 layout 键；不存在 → `None`，读库失败如实返回。
pub fn read_value(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    match conn.query_row(
        "SELECT value FROM layout WHERE key = ?1",
        [key],
        |r| r.get::<_, String>(0),
    ) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(format!("读取布局项 '{}' 失败: {}", key, e)),
    }
}

/// 批量保存 layout 键值：单事务（中途失败整体回滚）。
pub fn save_items(db: &Database, items: &HashMap<String, String>) -> Result<(), String> {
    db.with_conn_mut(|conn| {
        // 用 rusqlite 事务而非手写 BEGIN/COMMIT：出错时由 Drop 自动 ROLLBACK
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {}", e))?;
        {
            let mut stmt = tx
                .prepare("INSERT OR REPLACE INTO layout (key, value) VALUES (?1, ?2)")
                .map_err(|e| format!("准备布局保存语句失败: {}", e))?;
            for (k, v) in items {
                stmt.execute(rusqlite::params![k, v])
                    .map_err(|e| format!("保存布局项 '{}' 失败: {}", k, e))?;
            }
        }
        tx.commit().map_err(|e| format!("提交事务失败: {}", e))
    })
}

/// 读全部 layout 键值。
pub fn load_all(db: &Database) -> Result<HashMap<String, String>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT key, value FROM layout")
            .map_err(|e| format!("查询布局数据失败: {}", e))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>("key")?, row.get::<_, String>("value")?))
            })
            .map_err(|e| format!("读取布局数据失败: {}", e))?;
        let mut map = HashMap::new();
        for r in rows {
            let (k, v) = r.map_err(|e| format!("解析布局数据失败: {}", e))?;
            map.insert(k, v);
        }
        Ok(map)
    })
}

/// 删掉除 `keep` 以外的全部 layout 键，返回删除的行数。
pub fn clear_except(conn: &Connection, keep: &[&str]) -> Result<usize, String> {
    // 占位符按清单长度现生成，而不是写死 `?1`/`?2`：清单加一项却忘了改 SQL，结果是
    // 那一项没被保留下来（清库照常成功，只在用户下次看设置时才发现被重置了）。
    // 拼进 SQL 的只有 `?N` 这种编译期常量，值仍然走参数绑定。
    let placeholders = (1..=keep.len())
        .map(|i| format!("?{}", i))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("DELETE FROM layout WHERE key NOT IN ({})", placeholders);
    conn.execute(&sql, rusqlite::params_from_iter(keep.iter()))
        .map_err(|e| format!("清除布局数据失败: {}", e))
}
