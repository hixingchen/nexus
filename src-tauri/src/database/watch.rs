//! 文件监听配置的只读仓储（数据库访问层第一批）。
//!
//! 审计 ARCH-1：此前 `commands/watcher.rs` 直接写 SQL（两条几乎相同的 `SELECT … FROM services`
//! 投影 + 一条 `SELECT name FROM projects`）。把 SQL 收进 `database/` 后，命令层只做
//! 「行 → 领域对象（ServiceWatchConfig）」的解析与告警。
//!
//! 约定：仓储函数返回**原始行**（watch_paths 仍是 JSON 文本）——JSON 解析与无效路径告警
//! 属于业务层（错误文案要带服务名、走 log 告警），不塞进数据库层。

use super::Database;

/// `services` 表里与文件监听有关的一行原始数据。
#[derive(Debug, Clone)]
pub struct WatchRow {
    pub id: String,
    pub name: String,
    /// JSON 数组文本（可能为空 / 非法——由调用方解析并报错）
    pub watch_paths: String,
    pub watch_include: String,
    pub watch_exclude: String,
    pub restart_mode: i32,
}

impl Database {
    /// 项目显示名；不存在时返回「项目不存在」。
    pub fn project_name(&self, project_id: &str) -> Result<String, String> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT name FROM projects WHERE id=?1",
                [project_id],
                |row| row.get("name"),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => "项目不存在".to_string(),
                other => format!("读取项目失败: {}", other),
            })
        })
    }

    /// 读取单个服务的监听配置行。
    ///
    /// 只返回 restart_mode 为 1（确认重启）/ 2（自动重启）且属于该项目的行：
    /// 0=关闭监听、3=仅 AI 修改后重启（不挂文件监听），任何入口都不得让这两种模式实际监听；
    /// 同时限定 project_id——服务 id 全局唯一，但监听是项目维度资源。
    pub fn watch_row_for_service(
        &self,
        project_id: &str,
        service_id: &str,
    ) -> Result<Option<WatchRow>, String> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, watch_paths, watch_include, watch_exclude, restart_mode \
                     FROM services WHERE id=?1 AND project_id=?2 AND restart_mode IN (1,2)",
                )
                .map_err(|e| format!("查询服务失败: {}", e))?;
            let mut rows = stmt
                .query_map(rusqlite::params![service_id, project_id], row_to_watch_row)
                .map_err(|e| format!("读取服务数据失败: {}", e))?;
            match rows.next() {
                Some(r) => Ok(Some(r.map_err(|e| format!("解析服务数据失败: {}", e))?)),
                None => Ok(None),
            }
        })
    }

    /// 读取项目下所有启用监听的服务行（restart_mode IN (1,2) AND enabled=1）。
    pub fn watch_rows_for_project(&self, project_id: &str) -> Result<Vec<WatchRow>, String> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, watch_paths, watch_include, watch_exclude, restart_mode \
                     FROM services WHERE project_id=?1 AND restart_mode IN (1,2) AND enabled=1",
                )
                .map_err(|e| format!("查询文件监听服务列表失败: {}", e))?;
            let rows = stmt
                .query_map([project_id], row_to_watch_row)
                .map_err(|e| format!("读取文件监听服务数据失败: {}", e))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| format!("解析文件监听服务数据失败: {}", e))?);
            }
            Ok(out)
        })
    }
}

fn row_to_watch_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WatchRow> {
    Ok(WatchRow {
        id: row.get("id")?,
        name: row.get("name")?,
        watch_paths: row.get("watch_paths")?,
        watch_include: row.get("watch_include")?,
        watch_exclude: row.get("watch_exclude")?,
        restart_mode: row.get("restart_mode")?,
    })
}
