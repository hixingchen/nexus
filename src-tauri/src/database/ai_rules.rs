//! AI 规则（`ai_rules` / `ai_rules_history`）的仓储操作（数据库访问层第五批）。
//!
//! 从 `commands/ai_rules.rs` 迁出全部 SQL。默认规则正文由调用方传入
//! （`core::ai_rules::DEFAULT_RULES`）——数据库层不依赖 core。内容校验、预览、同步到 dsh
//! 等业务逻辑仍留在命令层。

use super::Database;
use rusqlite::{Connection, OptionalExtension};

#[derive(Debug, Clone)]
pub struct AiRulesRow {
    pub content: String,
    pub auto_optimize: bool,
    pub updated_at: String,
    pub last_synced_at: String,
    pub last_sync_error: String,
}

#[derive(Debug, Clone)]
pub struct AiRulesHistoryRow {
    pub id: i64,
    pub reason: String,
    pub source: String,
    pub created_at: String,
    pub content: String,
}

fn read_row_conn(conn: &Connection) -> Result<Option<AiRulesRow>, String> {
    conn.query_row(
        "SELECT content, auto_optimize, updated_at, last_synced_at, last_sync_error \
         FROM ai_rules WHERE id=1",
        [],
        |r| {
            Ok(AiRulesRow {
                content: r.get(0)?,
                auto_optimize: r.get::<_, i64>(1)? != 0,
                updated_at: r.get(2)?,
                last_synced_at: r.get(3)?,
                last_sync_error: r.get(4)?,
            })
        },
    )
    .optional()
    .map_err(|e| format!("读取 AI 规则失败: {}", e))
}

/// 取规则行；缺失时自愈回默认值（初始化已播种，但用户可能手工删过库行）。
pub fn ensure_row(db: &Database, default_rules: &str) -> Result<AiRulesRow, String> {
    if let Some(row) = db.with_conn(read_row_conn)? {
        return Ok(row);
    }
    db.with_conn_mut(|conn| {
        if read_row_conn(conn)?.is_none() {
            conn.execute(
                "INSERT OR IGNORE INTO ai_rules (id, content, auto_optimize) VALUES (1, ?1, 0)",
                [default_rules],
            )
            .map_err(|e| format!("初始化 AI 规则失败: {}", e))?;
            conn.execute(
                "INSERT INTO ai_rules_history (content, reason, source) VALUES (?1, '首次播种（内置默认规则）', 'default')",
                [default_rules],
            )
            .map_err(|e| format!("记录 AI 规则历史失败: {}", e))?;
        }
        read_row_conn(conn)?.ok_or_else(|| "AI 规则初始化失败".to_string())
    })
}

/// 写入规则正文；内容未变返回 false（不产生历史垃圾）。
/// 正文与历史版本必须原子落库：否则历史里缺了这一版，回滚就少一个锚点。
pub fn save_content(
    db: &Database,
    content: &str,
    reason: &str,
    source: &str,
) -> Result<bool, String> {
    db.with_conn_mut(|conn| {
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启规则事务失败: {}", e))?;
        let current: String = tx
            .query_row("SELECT content FROM ai_rules WHERE id=1", [], |r| r.get(0))
            .map_err(|e| format!("读取 AI 规则失败: {}", e))?;
        if current == content {
            return Ok(false);
        }
        tx.execute(
            "UPDATE ai_rules SET content=?1, updated_at=datetime('now') WHERE id=1",
            [content],
        )
        .map_err(|e| format!("保存 AI 规则失败: {}", e))?;
        tx.execute(
            "INSERT INTO ai_rules_history (content, reason, source) VALUES (?1, ?2, ?3)",
            rusqlite::params![content, reason, source],
        )
        .map_err(|e| format!("记录 AI 规则历史失败: {}", e))?;
        tx.commit()
            .map_err(|e| format!("提交规则事务失败: {}", e))?;
        Ok(true)
    })
}

pub fn set_auto_optimize(db: &Database, enabled: bool) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE ai_rules SET auto_optimize=?1 WHERE id=1",
            [if enabled { 1 } else { 0 }],
        )
        .map(|_| ())
        .map_err(|e| format!("保存自动优化开关失败: {}", e))
    })
}

/// 最近 `limit` 条历史（id 倒序，含全文——预览由调用方截取）。
pub fn history(db: &Database, limit: i64) -> Result<Vec<AiRulesHistoryRow>, String> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, reason, source, created_at, content FROM ai_rules_history \
                 ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| format!("查询规则历史失败: {}", e))?;
        let rows = stmt
            .query_map([limit], |r| {
                Ok(AiRulesHistoryRow {
                    id: r.get(0)?,
                    reason: r.get(1)?,
                    source: r.get(2)?,
                    created_at: r.get(3)?,
                    content: r.get(4)?,
                })
            })
            .map_err(|e| format!("读取规则历史失败: {}", e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析规则历史失败: {}", e))
    })
}

/// 按 id 取历史全文；不存在 → None。
pub fn history_item(db: &Database, id: i64) -> Result<Option<AiRulesHistoryRow>, String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, reason, source, created_at, content FROM ai_rules_history WHERE id=?1",
            [id],
            |r| {
                Ok(AiRulesHistoryRow {
                    id: r.get(0)?,
                    reason: r.get(1)?,
                    source: r.get(2)?,
                    created_at: r.get(3)?,
                    content: r.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|e| format!("读取历史版本失败: {}", e))
    })
}

/// 取某历史版本的正文（回滚时用）；不存在 → None。
pub fn history_content(db: &Database, id: i64) -> Result<Option<String>, String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT content FROM ai_rules_history WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("读取历史版本失败: {}", e))
    })
}

pub fn set_last_synced(db: &Database, now: &str) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE ai_rules SET last_synced_at=?1, last_sync_error='' WHERE id=1",
            [now],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
}

pub fn set_last_sync_error(db: &Database, reason: &str) -> Result<(), String> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE ai_rules SET last_sync_error=?1 WHERE id=1",
            [reason],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
}
