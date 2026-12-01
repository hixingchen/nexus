//! AI 规则的数据库读写 + 同步（命令层）。
//!
//! 数据库是唯一事实源；`core::ai_rules` 负责管理块的纯文本合并与落盘。
//! 所有写路径都留历史版本，自动优化/误改都能回滚。

use rusqlite::OptionalExtension;
use serde::Serialize;

use crate::core::ai_rules;
use crate::database::Database;

/// 设置页 / MCP 读取的规则视图（含同步状态，失败必须能被界面看见）。
#[derive(Debug, Clone, Serialize)]
pub struct AiRulesView {
    pub content: String,
    pub auto_optimize: bool,
    pub updated_at: String,
    /// 运行时同步目标（`$DSH_HOME/AGENTS.md`，默认 `~/.dsh/AGENTS.md`）
    pub effective_path: Option<String>,
    pub last_synced_at: String,
    pub last_sync_error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AiRulesHistoryItem {
    pub id: i64,
    pub reason: String,
    pub source: String,
    pub created_at: String,
    /// 列表预览（前 160 字符、空白折叠）；回滚时由服务端按 id 读取全文
    pub preview: String,
}

/// 单个历史版本的全文（设置页「查看」用，Markdown 预览渲染）。
#[derive(Debug, Clone, Serialize)]
pub struct AiRulesHistoryDetail {
    pub id: i64,
    pub reason: String,
    pub source: String,
    pub created_at: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub(crate) struct AiRulesRow {
    pub content: String,
    pub auto_optimize: bool,
    pub updated_at: String,
    pub last_synced_at: String,
    pub last_sync_error: String,
}

fn read_row_conn(conn: &rusqlite::Connection) -> Result<Option<AiRulesRow>, String> {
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
pub(crate) fn ensure_row(db: &Database) -> Result<AiRulesRow, String> {
    if let Some(row) = db.with_conn(read_row_conn)? {
        return Ok(row);
    }
    db.with_conn_mut(|conn| {
        if read_row_conn(conn)?.is_none() {
            conn.execute(
                "INSERT OR IGNORE INTO ai_rules (id, content, auto_optimize) VALUES (1, ?1, 0)",
                [ai_rules::DEFAULT_RULES],
            )
            .map_err(|e| format!("初始化 AI 规则失败: {}", e))?;
            conn.execute(
                "INSERT INTO ai_rules_history (content, reason, source) VALUES (?1, '首次播种（内置默认规则）', 'default')",
                [ai_rules::DEFAULT_RULES],
            )
            .map_err(|e| format!("记录 AI 规则历史失败: {}", e))?;
        }
        read_row_conn(conn)?.ok_or_else(|| "AI 规则初始化失败".to_string())
    })
}

pub(crate) fn view(db: &Database) -> Result<AiRulesView, String> {
    let row = ensure_row(db)?;
    Ok(AiRulesView {
        content: row.content,
        auto_optimize: row.auto_optimize,
        updated_at: row.updated_at,
        effective_path: crate::core::ai::dsh_storage_dir()
            .map(|dir| dir.join("AGENTS.md").display().to_string()),
        last_synced_at: row.last_synced_at,
        last_sync_error: row.last_sync_error,
    })
}

/// 写入规则正文；内容未变返回 false（不产生历史垃圾）。
pub(crate) fn save_content_db(
    db: &Database,
    content: &str,
    reason: &str,
    source: &str,
) -> Result<bool, String> {
    ai_rules::validate_rules(content)?;
    ensure_row(db)?;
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
        // 正文与历史版本必须原子落库：否则历史里缺了这一版，回滚就少一个锚点
        tx.commit()
            .map_err(|e| format!("提交规则事务失败: {}", e))?;
        Ok(true)
    })
}

pub(crate) fn set_auto_optimize_db(db: &Database, enabled: bool) -> Result<(), String> {
    ensure_row(db)?;
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE ai_rules SET auto_optimize=?1 WHERE id=1",
            [if enabled { 1 } else { 0 }],
        )
        .map(|_| ())
        .map_err(|e| format!("保存自动优化开关失败: {}", e))
    })
}

pub(crate) fn auto_optimize_enabled(db: &Database) -> Result<bool, String> {
    Ok(ensure_row(db)?.auto_optimize)
}

pub(crate) fn current_content(db: &Database) -> Result<String, String> {
    Ok(ensure_row(db)?.content)
}

fn preview(content: &str) -> String {
    let one_line = content.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(160).collect()
}

pub(crate) fn history_db(db: &Database, limit: i64) -> Result<Vec<AiRulesHistoryItem>, String> {
    let limit = limit.clamp(1, 200);
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, reason, source, created_at, content FROM ai_rules_history \
                 ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| format!("查询规则历史失败: {}", e))?;
        let rows = stmt
            .query_map([limit], |r| {
                let content: String = r.get(4)?;
                Ok(AiRulesHistoryItem {
                    id: r.get(0)?,
                    reason: r.get(1)?,
                    source: r.get(2)?,
                    created_at: r.get(3)?,
                    preview: preview(&content),
                })
            })
            .map_err(|e| format!("读取规则历史失败: {}", e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析规则历史失败: {}", e))
    })
}

pub(crate) fn history_item_db(db: &Database, id: i64) -> Result<AiRulesHistoryDetail, String> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, reason, source, created_at, content FROM ai_rules_history WHERE id=?1",
            [id],
            |r| {
                Ok(AiRulesHistoryDetail {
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
    })?
    .ok_or_else(|| format!("历史版本不存在: #{}", id))
}

pub(crate) fn restore_db(db: &Database, id: i64) -> Result<bool, String> {
    let content: String = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT content FROM ai_rules_history WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("读取历史版本失败: {}", e))
        })?
        .ok_or_else(|| format!("历史版本不存在: #{}", id))?;
    save_content_db(db, &content, &format!("回滚到历史版本 #{}", id), "restore")
}

/// 把数据库规则同步到 dsh，并把结果写回 ai_rules（设置页可见）。
///
/// 返回 Err 时调用方通常不中止主操作（保存/启动），但错误已经落库并带原因。
pub(crate) fn sync_now(db: &Database) -> Result<ai_rules::SyncOutcome, String> {
    let content = current_content(db)?;
    let result = ai_rules::sync_rules_to_dsh(&content);
    match &result {
        Ok(_) => {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let _ = db.with_conn(|conn| {
                conn.execute(
                    "UPDATE ai_rules SET last_synced_at=?1, last_sync_error='' WHERE id=1",
                    [now],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            });
        }
        Err(e) => {
            let reason = e.clone();
            let _ = db.with_conn(|conn| {
                conn.execute(
                    "UPDATE ai_rules SET last_sync_error=?1 WHERE id=1",
                    [reason],
                )
                .map(|_| ())
                .map_err(|err| err.to_string())
            });
        }
    }
    result
}

/// 保存 + 同步；同步失败不把保存判失败，而是体现在返回视图的 `last_sync_error`。
pub(crate) fn save_and_sync(
    db: &Database,
    content: &str,
    reason: &str,
    source: &str,
) -> Result<AiRulesView, String> {
    save_content_db(db, content, reason, source)?;
    if let Err(e) = sync_now(db) {
        log::warn!("[ai-rules] 同步到 dsh 失败: {}", e);
    }
    view(db)
}

/// AI 自动优化：在经验规则节追加一行，并同步。是否弹确认由 MCP 层根据开关决定。
pub(crate) fn append_and_sync(
    db: &Database,
    rule: &str,
    trigger: Option<&str>,
) -> Result<AiRulesView, String> {
    let current = current_content(db)?;
    let next = ai_rules::append_experience_rule(&current, rule)?;
    let reason = match trigger.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("AI 自动优化（触发：{}）", t),
        None => "AI 自动优化".to_string(),
    };
    save_and_sync(db, &next, &reason, "ai")
}

// ─── Tauri 命令 ──────────────────────────────────────────────

#[tauri::command]
pub fn get_ai_rules(state: tauri::State<crate::AppState>) -> Result<AiRulesView, String> {
    view(&state.db)
}

#[tauri::command]
pub fn save_ai_rules(
    state: tauri::State<crate::AppState>,
    content: String,
    reason: Option<String>,
) -> Result<AiRulesView, String> {
    let reason = reason
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "设置页保存".to_string());
    save_and_sync(&state.db, &content, &reason, "user")
}

#[tauri::command]
pub fn set_ai_rules_auto_optimize(
    state: tauri::State<crate::AppState>,
    enabled: bool,
) -> Result<AiRulesView, String> {
    set_auto_optimize_db(&state.db, enabled)?;
    view(&state.db)
}

#[tauri::command]
pub fn reset_ai_rules(state: tauri::State<crate::AppState>) -> Result<AiRulesView, String> {
    save_and_sync(&state.db, ai_rules::DEFAULT_RULES, "恢复默认规则", "default")
}

#[tauri::command]
pub fn list_ai_rules_history(
    state: tauri::State<crate::AppState>,
    limit: Option<i64>,
) -> Result<Vec<AiRulesHistoryItem>, String> {
    history_db(&state.db, limit.unwrap_or(30))
}

#[tauri::command]
pub fn get_ai_rules_history_item(
    state: tauri::State<crate::AppState>,
    id: i64,
) -> Result<AiRulesHistoryDetail, String> {
    history_item_db(&state.db, id)
}

#[tauri::command]
pub fn restore_ai_rules(
    state: tauri::State<crate::AppState>,
    id: i64,
) -> Result<AiRulesView, String> {
    restore_db(&state.db, id)?;
    if let Err(e) = sync_now(&state.db) {
        log::warn!("[ai-rules] 回滚后同步失败: {}", e);
    }
    view(&state.db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{init_schema, Database};

    fn test_db() -> Database {
        let conn = rusqlite::Connection::open_in_memory().expect("内存库");
        init_schema(&conn).expect("建表");
        Database::from_connection(conn)
    }

    #[test]
    fn seeded_rules_are_visible_and_default() {
        let db = test_db();
        let view = view(&db).expect("读取视图");
        assert_eq!(view.content, ai_rules::DEFAULT_RULES);
        assert!(!view.auto_optimize);
        assert!(view.last_sync_error.is_empty());
        assert!(view.effective_path.as_deref().unwrap_or("").ends_with("AGENTS.md"));
    }

    #[test]
    fn save_updates_history_but_skips_unchanged() {
        let db = test_db();
        assert!(save_content_db(&db, "规则 v1", "第一次", "user").unwrap());
        assert!(!save_content_db(&db, "规则 v1", "重复保存", "user").unwrap(), "内容没变不产生历史");
        assert!(save_content_db(&db, "规则 v2", "第二次", "user").unwrap());
        let hist = history_db(&db, 10).unwrap();
        // 首次播种 + 两次修改 = 3 条
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0].reason, "第二次");
        assert_eq!(hist[1].reason, "第一次");
        assert_eq!(hist[2].source, "default");
    }

    #[test]
    fn append_rule_updates_content_and_rejects_duplicate() {
        let db = test_db();
        append_and_sync(&db, "遇到陈旧实例先确认进程与代码版本", Some("重启旧实例误导排查"))
            .expect("追加经验规则");
        let content = current_content(&db).unwrap();
        assert!(content.contains("遇到陈旧实例先确认进程与代码版本"));
        assert!(append_and_sync(&db, "遇到陈旧实例先确认进程与代码版本", None).is_err());
        // 触发原因进历史，不进规则正文
        let hist = history_db(&db, 5).unwrap();
        assert!(hist[0].reason.contains("重启旧实例误导排查"), "{}", hist[0].reason);
        assert!(!hist[0].preview.contains("触发"));
    }

    #[test]
    fn restore_rolls_back_content() {
        let db = test_db();
        save_content_db(&db, "版本 A", "A", "user").unwrap();
        save_content_db(&db, "版本 B", "B", "user").unwrap();
        let hist = history_db(&db, 10).unwrap();
        let a = hist.iter().find(|h| h.reason == "A").expect("历史里有 A");
        let detail = history_item_db(&db, a.id).expect("查看历史全文");
        assert_eq!(detail.content, "版本 A");
        assert_eq!(detail.reason, "A");
        restore_db(&db, a.id).expect("回滚");
        assert_eq!(current_content(&db).unwrap(), "版本 A");
        assert_eq!(history_db(&db, 1).unwrap()[0].source, "restore");
        assert!(history_item_db(&db, 999_999).is_err(), "不存在的历史版本必须报错");
    }

    #[test]
    fn save_rejects_markers_and_oversize() {
        let db = test_db();
        assert!(save_content_db(&db, ai_rules::BEGIN_MARKER, "坏", "user").is_err());
        assert!(save_content_db(&db, &"a".repeat(ai_rules::MAX_RULES_BYTES + 1), "大", "user").is_err());
    }

    #[test]
    fn auto_optimize_flag_persists() {
        let db = test_db();
        assert!(!auto_optimize_enabled(&db).unwrap());
        set_auto_optimize_db(&db, true).unwrap();
        assert!(auto_optimize_enabled(&db).unwrap());
        assert!(view(&db).unwrap().auto_optimize);
    }
}
