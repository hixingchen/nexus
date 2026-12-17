//! 开机启动（boot）相关读写的仓储（数据库访问层第九批）。
//!
//! 从 `commands/boot.rs` 迁出 6 处 SQL：模式下的服务计数、配置兜底（开关 + 凭据模式）、
//! 状态页存在性映射（services → project、projects id 集）、已配置开机服务列表、开关更新。
//! 计划任务 / runner / manifest 等操作系统侧逻辑仍留在 `commands/boot.rs` 与 `core::boot`。

use super::Database;
use std::collections::{HashMap, HashSet};

/// 指定凭据模式下已开启开机启动的服务数（读失败按 0——调用方只用于提示/门槛）。
pub fn boot_service_count(db: &Database, mode: &str) -> usize {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM services WHERE boot_enabled=1 AND boot_credential_mode=?1",
            [mode],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n as usize)
        .map_err(|e| format!("统计开机启动服务失败: {}", e))
    })
    .unwrap_or(0)
}

/// 服务的开机启动开关 + 凭据模式（状态文件里没有记录时用配置兜底）。
pub fn service_boot_config(db: &Database, service_id: &str) -> Option<(bool, String)> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT boot_enabled, boot_credential_mode FROM services WHERE id=?1",
            [service_id],
            |r| Ok((r.get::<_, i32>(0)? != 0, r.get::<_, String>(1)?)),
        )
        .map_err(|e| e.to_string())
    })
    .ok()
}

/// 状态页的存在性判断：服务 → 项目 映射 + 项目 id 集合。
///
/// 已删除的、且进程已不在的记录不再展示；进程仍在的保留警示项（数据库记录没了，
/// 界面上没有停止入口）。
pub fn existence_maps(
    db: &Database,
) -> Result<(HashMap<String, String>, HashSet<String>), String> {
    db.with_conn(|conn| {
        let mut svc_stmt = conn
            .prepare("SELECT id, project_id FROM services")
            .map_err(|e| format!("查询服务存在性失败: {}", e))?;
        let svc_rows = svc_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| format!("读取服务存在性失败: {}", e))?;
        let mut service_project = HashMap::new();
        for row in svc_rows {
            let (id, project_id) = row.map_err(|e| format!("解析服务存在性失败: {}", e))?;
            service_project.insert(id, project_id);
        }
        let mut proj_stmt = conn
            .prepare("SELECT id FROM projects")
            .map_err(|e| format!("查询项目存在性失败: {}", e))?;
        let proj_rows = proj_stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("读取项目存在性失败: {}", e))?;
        let mut project_ids = HashSet::new();
        for row in proj_rows {
            project_ids.insert(row.map_err(|e| format!("解析项目存在性失败: {}", e))?);
        }
        Ok((service_project, project_ids))
    })
}

/// 已配置开机启动的服务：id、name、project_id、boot_credential_mode。
pub fn configured_boot_services(
    db: &Database,
) -> Result<Vec<(String, String, String, String)>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, project_id, boot_credential_mode \
                 FROM services WHERE boot_enabled=1",
            )
            .map_err(|e| format!("查询开机启动服务失败: {}", e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| format!("读取开机启动服务失败: {}", e))?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row.map_err(|e| format!("解析开机启动服务失败: {}", e))?);
        }
        Ok(v)
    })
}

/// 快速开/关服务的开机启动开关；返回受影响行数（0 = 服务不存在）。
pub fn set_service_boot_enabled(
    db: &Database,
    service_id: &str,
    enabled: bool,
) -> Result<usize, String> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE services SET boot_enabled=?1 WHERE id=?2",
            rusqlite::params![if enabled { 1 } else { 0 }, service_id],
        )
        .map_err(|e| format!("更新开机启动开关失败: {}", e))
    })
}
