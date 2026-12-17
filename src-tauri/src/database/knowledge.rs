//! 项目知识库（`project_knowledge`）的仓储操作（数据库访问层第六批）。
//!
//! 从 `core/knowledge.rs` 迁出全部 SQL 与写事务（按事实去重 / 按 id 更新 / 条目上限检查）。
//! 字段校验、导出导入（zip）、目录摘要渲染等业务逻辑仍留在 `core::knowledge`。

use super::Database;
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProjectKnowledge {
    pub id: String,
    pub project_id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    /// 写入来源：`ai`（会话中由 AI 记录）或 `user`（界面手工编辑）
    pub source: String,
    pub created_at: String,
    pub updated_at: String,
    /// 上次核实时间（UTC `YYYY-MM-DD HH:MM:SS`；空串 = 未知）。超过 `core::knowledge::VERIFY_STALE_DAYS`
    /// 天未核实 → 摘要与界面标「待核实」；`verify` 只刷新它，`updated_at` 只在内容变过时动。
    pub last_verified_at: String,
}

fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectKnowledge> {
    Ok(ProjectKnowledge {
        id: row.get("id")?,
        project_id: row.get("project_id")?,
        kind: row.get("kind")?,
        title: row.get("title")?,
        content: row.get("content")?,
        source: row.get("source")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        last_verified_at: row.get("last_verified_at")?,
    })
}

const SELECT_COLUMNS: &str =
    "id, project_id, kind, title, content, source, created_at, updated_at, last_verified_at";

/// 把用户输入转成「字面包含」的 LIKE 模式：`%` `_` `\` 先转义，配合 `ESCAPE '\'`。
/// 不转义的话搜「100%」会被当通配符（匹配所有含 100 的条目），与「包含匹配」的承诺不符。
fn escape_like(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for ch in q.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 列出条目的 SQL 主体（query 过滤标题与内容）。两处分用（list / digest）保持列一致。
fn query_entries(
    conn: &Connection,
    project_id: &str,
    query: Option<&str>,
    limit: usize,
) -> Result<Vec<ProjectKnowledge>, String> {
    let pattern = query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(|q| format!("%{}%", escape_like(q)));
    let mut out = Vec::new();
    match pattern {
        Some(pattern) => {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM project_knowledge \
                     WHERE project_id=?1 AND (title LIKE ?2 ESCAPE '\\' OR content LIKE ?2 ESCAPE '\\') \
                     ORDER BY updated_at DESC, title ASC LIMIT ?3"
                ))
                .map_err(|e| format!("查询项目知识失败: {e}"))?;
            let rows = stmt
                .query_map(params![project_id, pattern, limit as i64], row_to_entry)
                .map_err(|e| format!("查询项目知识失败: {e}"))?;
            for r in rows {
                out.push(r.map_err(|e| format!("读取项目知识失败: {e}"))?);
            }
        }
        None => {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM project_knowledge \
                     WHERE project_id=?1 ORDER BY updated_at DESC, title ASC LIMIT ?2"
                ))
                .map_err(|e| format!("查询项目知识失败: {e}"))?;
            let rows = stmt
                .query_map(params![project_id, limit as i64], row_to_entry)
                .map_err(|e| format!("读取项目知识失败: {e}"))?;
            for r in rows {
                out.push(r.map_err(|e| format!("读取项目知识失败: {e}"))?);
            }
        }
    }
    Ok(out)
}

/// 列出项目知识（按更新时间倒序）；`query` 为标题/内容的包含匹配。
pub fn list(
    db: &Database,
    project_id: &str,
    query: Option<&str>,
    limit: usize,
) -> Result<Vec<ProjectKnowledge>, String> {
    db.with_conn(|conn| query_entries(conn, project_id, query, limit))
}

/// 按 id 查一条知识（MCP 删除前校验归属用）。
pub fn find(db: &Database, id: &str) -> Result<Option<ProjectKnowledge>, String> {
    db.with_conn(|conn| {
        conn.query_row(
            &format!("SELECT {SELECT_COLUMNS} FROM project_knowledge WHERE id=?1"),
            [id],
            row_to_entry,
        )
        .optional()
        .map_err(|e| format!("读取项目知识失败: {e}"))
    })
}

/// 删除一条知识；返回是否真的删除了（id 不存在 = false）。
pub fn delete(db: &Database, id: &str) -> Result<bool, String> {
    db.with_conn_mut(|conn| {
        let affected = conn
            .execute("DELETE FROM project_knowledge WHERE id=?1", [id])
            .map_err(|e| format!("删除项目知识失败: {e}"))?;
        Ok(affected > 0)
    })
}

/// 项目必须存在（知识不挂在空气上，也避免孤儿数据）——写事务内第一步。
fn ensure_project_exists(tx: &rusqlite::Transaction<'_>, project_id: &str) -> Result<(), String> {
    let project_exists: bool = tx
        .query_row(
            "SELECT COUNT(*) > 0 FROM projects WHERE id=?1",
            [project_id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !project_exists {
        return Err("所属项目不存在".into());
    }
    Ok(())
}

fn fetch_entry(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> Result<ProjectKnowledge, String> {
    tx.query_row(
        &format!("SELECT {SELECT_COLUMNS} FROM project_knowledge WHERE id=?1"),
        [id],
        row_to_entry,
    )
    .map_err(|e| format!("读取项目知识失败: {e}"))
}

/// 按事实去重写入（AI）：同 (kind,title) 更新 content，否则插入并检查条目上限。
/// 写入即视为「此刻核实过」：`last_verified_at` 一并刷新为现在（导入走 `import_batch`，
/// 显式带原核实时间）。
pub fn upsert_by_fact(
    db: &Database,
    project_id: &str,
    kind: &str,
    title: &str,
    content: &str,
    source: &str,
    max_entries: usize,
) -> Result<ProjectKnowledge, String> {
    db.with_conn_mut(|conn| {
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {e}"))?;
        ensure_project_exists(&tx, project_id)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM project_knowledge WHERE project_id=?1 AND kind=?2 AND title=?3",
                params![project_id, kind, title],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("查询已有条目失败: {e}"))?;
        let id = match existing {
            Some(id) => {
                tx.execute(
                    "UPDATE project_knowledge \
                     SET content=?1, source=?2, updated_at=datetime('now'), \
                         last_verified_at=datetime('now') \
                     WHERE id=?3",
                    params![content, source, id],
                )
                .map_err(|e| format!("更新项目知识失败: {e}"))?;
                id
            }
            None => {
                let count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM project_knowledge WHERE project_id=?1",
                        [project_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| format!("统计项目知识失败: {e}"))?;
                if count as usize >= max_entries {
                    return Err(format!(
                        "项目知识已达上限（{max_entries} 条）：请先合并/删除旧条目，\
                         知识库只放少量高价值事实"
                    ));
                }
                let id = uuid::Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO project_knowledge \
                         (id, project_id, kind, title, content, source, last_verified_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'))",
                    params![id, project_id, kind, title, content, source],
                )
                .map_err(|e| format!("写入项目知识失败: {e}"))?;
                id
            }
        };
        let entry = fetch_entry(&tx, &id)?;
        tx.commit().map_err(|e| format!("提交事务失败: {e}"))?;
        Ok(entry)
    })
}

/// 条目必须存在且属于当前项目（编辑 / 核实共用；防跨项目改别人的知识）。
fn ensure_entry_owned(
    tx: &rusqlite::Transaction<'_>,
    project_id: &str,
    id: &str,
) -> Result<(), String> {
    let owner: Option<String> = tx
        .query_row(
            "SELECT project_id FROM project_knowledge WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("查询知识条目失败: {e}"))?;
    match owner {
        None => Err("知识条目不存在（可能已被删除）".into()),
        Some(owner) if owner != project_id => Err("知识条目不属于当前项目".into()),
        Some(_) => Ok(()),
    }
}

/// 按 id 更新（界面编辑）：允许改 kind/title；撞同项目同类别同名条目时拒绝。
pub fn update_by_id(
    db: &Database,
    project_id: &str,
    id: &str,
    kind: &str,
    title: &str,
    content: &str,
    source: &str,
) -> Result<ProjectKnowledge, String> {
    db.with_conn_mut(|conn| {
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {e}"))?;
        ensure_project_exists(&tx, project_id)?;
        ensure_entry_owned(&tx, project_id, id)?;
        // 改标题可能撞上同项目同类别下的另一条：拒绝，不覆盖别人
        let conflict: Option<String> = tx
            .query_row(
                "SELECT id FROM project_knowledge \
                 WHERE project_id=?1 AND kind=?2 AND title=?3 AND id<>?4",
                params![project_id, kind, title, id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("查询同名条目失败: {e}"))?;
        if conflict.is_some() {
            return Err("同类别下已存在同名条目；请换个标题，或直接编辑那一条".into());
        }
        tx.execute(
            "UPDATE project_knowledge \
             SET kind=?1, title=?2, content=?3, source=?4, updated_at=datetime('now'), \
                 last_verified_at=datetime('now') \
             WHERE id=?5",
            params![kind, title, content, source, id],
        )
        .map_err(|e| format!("更新项目知识失败: {e}"))?;
        let entry = fetch_entry(&tx, id)?;
        tx.commit().map_err(|e| format!("提交事务失败: {e}"))?;
        Ok(entry)
    })
}

/// 标记「刚核实」：只刷新 `last_verified_at`，不改内容、不动 `updated_at`
/// （`updated_at` 只在内容/标题/类别变过时才动）。
pub fn verify_by_id(
    db: &Database,
    project_id: &str,
    id: &str,
) -> Result<ProjectKnowledge, String> {
    db.with_conn_mut(|conn| {
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {e}"))?;
        ensure_project_exists(&tx, project_id)?;
        ensure_entry_owned(&tx, project_id, id)?;
        tx.execute(
            "UPDATE project_knowledge SET last_verified_at=datetime('now') WHERE id=?1",
            [id],
        )
        .map_err(|e| format!("刷新核实时间失败: {e}"))?;
        let entry = fetch_entry(&tx, id)?;
        tx.commit().map_err(|e| format!("提交事务失败: {e}"))?;
        Ok(entry)
    })
}

/// 导入用：已通过业务校验的一条知识。
pub struct ImportEntry {
    pub kind: String,
    pub title: String,
    pub content: String,
    pub source: String,
    /// 已规范化的核实时间；空串 → 以导入时刻为准
    pub last_verified_at: String,
}

/// 批量导入结果：`rejected` = 因项目已达条目上限被跳过的条数（`errors` 只留前几条原因）。
pub struct ImportBatchOutcome {
    pub inserted: usize,
    pub updated: usize,
    pub rejected: usize,
    pub errors: Vec<String>,
}

/// 批量导入（**整批一个事务**）：按 (kind,title) 更新或新增；新增受条目上限约束
/// （超限条目跳过并禁用原因，不算失败——与逐条导入的语义一致）。任何 SQL 错误整体回滚。
///
/// 为什么整批一个事务：逐条 `upsert` 每条都开事务 + 提交（旧实现，审计指出），
/// 500 条导入要提交 500 次；而且中途出错会留下「导入了一半」的数据。
pub fn import_batch(
    db: &Database,
    project_id: &str,
    items: &[ImportEntry],
    max_entries: usize,
) -> Result<ImportBatchOutcome, String> {
    db.with_conn_mut(|conn| {
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {e}"))?;
        ensure_project_exists(&tx, project_id)?;
        let mut inserted = 0usize;
        let mut updated = 0usize;
        let mut rejected = 0usize;
        let mut errors: Vec<String> = Vec::new();
        let mut count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM project_knowledge WHERE project_id=?1",
                [project_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("统计项目知识失败: {e}"))?;
        for item in items {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM project_knowledge WHERE project_id=?1 AND kind=?2 AND title=?3",
                    params![project_id, item.kind, item.title],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("查询已有条目失败: {e}"))?;
            if let Some(id) = existing {
                tx.execute(
                    "UPDATE project_knowledge \
                     SET content=?1, source=?2, updated_at=datetime('now'), \
                         last_verified_at=COALESCE(NULLIF(?3, ''), datetime('now')) \
                     WHERE id=?4",
                    params![item.content, item.source, item.last_verified_at, id],
                )
                .map_err(|e| format!("更新项目知识失败: {e}"))?;
                updated += 1;
                continue;
            }
            if count as usize >= max_entries {
                rejected += 1;
                if errors.len() < 5 {
                    errors.push(format!(
                        "「{}」: 项目知识已达上限（{max_entries} 条）：请先合并/删除旧条目，知识库只放少量高价值事实",
                        item.title
                    ));
                }
                continue;
            }
            let id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO project_knowledge \
                     (id, project_id, kind, title, content, source, last_verified_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, COALESCE(NULLIF(?7, ''), datetime('now')))",
                params![
                    id,
                    project_id,
                    item.kind,
                    item.title,
                    item.content,
                    item.source,
                    item.last_verified_at
                ],
            )
            .map_err(|e| format!("写入项目知识失败: {e}"))?;
            count += 1;
            inserted += 1;
        }
        tx.commit().map_err(|e| format!("提交事务失败: {e}"))?;
        Ok(ImportBatchOutcome { inserted, updated, rejected, errors })
    })
}
