//! 项目知识库：AI 跨会话积累的**项目事实**（依赖关系、启动方式、踩坑、约定）。
//!
//! 定位与边界（设计时确认过）：
//! - 这里只存"换个项目就不成立"的事实；全局行为准则走 AI 规则（`core/ai_rules.rs`），
//!   Nexus 级通用知识暂不单列（用 AI 规则兜）。
//! - 条目跟随项目生命周期：表上 `ON DELETE CASCADE`，复制项目不复制（保留字面意义：
//!   知识是会话里现场积累的，复制出来的项目重新积累）。
//! - **不重复可查的配置**：服务命令/端口这些能直接查库或看配置的，不应写进知识；
//!   知识存的是推导结论与验证方法（见 MCP 工具描述的使用约定）。
//! - 注入给**目录**：覆盖全部条目的标题（最近若干条再带一句结论），详情由 AI 通过
//!   `get_project_knowledge` 按需拉取。条数不设上限——标题很便宜，漏掉条目才是真损失。

use std::io::{Cursor, Read, Write};

use rusqlite::{params, Connection, OptionalExtension};

use crate::database::Database;

/// 每个项目的条目上限：知识库是"少量高价值事实"，不是日志。
pub const MAX_ENTRIES_PER_PROJECT: usize = 100;
/// 单条内容长度上限（字符）
pub const MAX_CONTENT_CHARS: usize = 2000;
/// 标题长度上限（字符）
pub const MAX_TITLE_CHARS: usize = 120;
/// 注入摘要时每条内容截断的长度（字符）：摘要只给"一句话结论"
pub const DIGEST_CONTENT_CHARS: usize = 120;
/// 目录里**带摘要**的条目数：摘要是大头（约 140 字符/条），标题只要 ~26 字符。
/// 之前把「条数」和「带不带摘要」绑成一个上限，导致超过该数的条目永远进不了上下文；
/// 现在拆开：条数覆盖全量，摘要只给最近这些。
pub const DIGEST_BRIEF_ITEMS: usize = 12;
/// 一份目录的字符硬上限（注入是会话成本）。超预算时先丢摘要、再截列表，
/// 并在末尾显式写出"另有 N 条未列出"——静默截断会让模型以为看全了。
pub const DIGEST_MAX_CHARS: usize = 6000;
/// 退化渲染（丢了摘要仍超预算）时标题的截断长度
pub const DIGEST_TITLE_CHARS: usize = 80;

/// 允许的类别（固定集合，避免碎片化；AI 写入时选最接近的一个）
pub const KINDS: [&str; 5] = ["dependency", "startup", "pitfall", "convention", "note"];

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
}

fn validate_kind(kind: &str) -> Result<String, String> {
    let kind = kind.trim();
    if KINDS.contains(&kind) {
        Ok(kind.to_string())
    } else {
        Err(format!("kind 必须是 {} 之一", KINDS.join(" / ")))
    }
}

fn validate_title(title: &str) -> Result<String, String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("标题不能为空".into());
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("标题过长（上限 {MAX_TITLE_CHARS} 字符），请写一句短事实"));
    }
    Ok(title.to_string())
}

fn validate_content(content: &str) -> Result<String, String> {
    let content = content.trim();
    if content.is_empty() {
        return Err("内容不能为空".into());
    }
    if content.chars().count() > MAX_CONTENT_CHARS {
        return Err(format!(
            "内容过长（上限 {MAX_CONTENT_CHARS} 字符）；请提炼结论，细节交给代码/配置"
        ));
    }
    Ok(content.to_string())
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
    })
}

const SELECT_COLUMNS: &str =
    "id, project_id, kind, title, content, source, created_at, updated_at";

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
        .map(|q| format!("%{q}%"));
    let mut out = Vec::new();
    match pattern {
        Some(pattern) => {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SELECT_COLUMNS} FROM project_knowledge \
                     WHERE project_id=?1 AND (title LIKE ?2 OR content LIKE ?2) \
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
) -> Result<Vec<ProjectKnowledge>, String> {
    db.with_conn(|conn| query_entries(conn, project_id, query, MAX_ENTRIES_PER_PROJECT))
}

/// 写入（按 kind + title 去重更新；不存在才插入并检查条目上限）。
///
/// 去重是刻意的：同一事实重复追加会让注入摘要互相矛盾。AI 更新已有事实时
/// 应复用原 kind/title，只改 content。**界面上的"编辑"不要用这个**——用户改标题
/// 时按 (kind,title) 会匹配不到原条目而新建一条，编辑应走 `update`（按 id）。
pub fn upsert(
    db: &Database,
    project_id: &str,
    kind: &str,
    title: &str,
    content: &str,
    source: &str,
) -> Result<ProjectKnowledge, String> {
    write_entry(db, project_id, None, kind, title, content, source)
}

/// 按 id 更新（界面"编辑"语义）：允许改标题/类别，**不会新增条目**。
///
/// 与 `upsert` 的分工：AI 按事实去重（kind+title），用户按条目编辑（id）。
/// 改标题撞上同项目下已有的同类别条目时拒绝，而不是覆盖别人的条目。
pub fn update(
    db: &Database,
    project_id: &str,
    id: &str,
    kind: &str,
    title: &str,
    content: &str,
    source: &str,
) -> Result<ProjectKnowledge, String> {
    if id.trim().is_empty() {
        return Err("知识ID不能为空".into());
    }
    write_entry(db, project_id, Some(id.trim()), kind, title, content, source)
}

fn write_entry(
    db: &Database,
    project_id: &str,
    existing_id: Option<&str>,
    kind: &str,
    title: &str,
    content: &str,
    source: &str,
) -> Result<ProjectKnowledge, String> {
    let kind = validate_kind(kind)?;
    let title = validate_title(title)?;
    let content = validate_content(content)?;
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    let source = source.trim();
    let source = if source.is_empty() { "ai" } else { source };

    db.with_conn_mut(|conn| {
        let tx = conn.transaction().map_err(|e| format!("开启事务失败: {e}"))?;
        // 项目必须存在：知识不挂在空气上（也避免产生孤儿数据）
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

        let id = match existing_id {
            // ── 按 id 更新（界面编辑） ──
            Some(id) => {
                let owner: Option<String> = tx
                    .query_row(
                        "SELECT project_id FROM project_knowledge WHERE id=?1",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| format!("查询知识条目失败: {e}"))?;
                match owner {
                    None => return Err("知识条目不存在（可能已被删除）".into()),
                    Some(owner) if owner != project_id => {
                        return Err("知识条目不属于当前项目".into());
                    }
                    Some(_) => {}
                }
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
                     SET kind=?1, title=?2, content=?3, source=?4, updated_at=datetime('now') \
                     WHERE id=?5",
                    params![kind, title, content, source, id],
                )
                .map_err(|e| format!("更新项目知识失败: {e}"))?;
                id.to_string()
            }
            // ── 按事实去重写入（AI） ──
            None => {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT id FROM project_knowledge WHERE project_id=?1 AND kind=?2 AND title=?3",
                        params![project_id, kind, title],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| format!("查询已有条目失败: {e}"))?;
                match existing {
                    Some(id) => {
                        tx.execute(
                            "UPDATE project_knowledge SET content=?1, source=?2, updated_at=datetime('now') WHERE id=?3",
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
                        if count as usize >= MAX_ENTRIES_PER_PROJECT {
                            return Err(format!(
                                "项目知识已达上限（{MAX_ENTRIES_PER_PROJECT} 条）：请先合并/删除旧条目，\
                                 知识库只放少量高价值事实"
                            ));
                        }
                        let id = uuid::Uuid::new_v4().to_string();
                        tx.execute(
                            "INSERT INTO project_knowledge (id, project_id, kind, title, content, source) \
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                            params![id, project_id, kind, title, content, source],
                        )
                        .map_err(|e| format!("写入项目知识失败: {e}"))?;
                        id
                    }
                }
            }
        };

        let entry = tx
            .query_row(
                &format!("SELECT {SELECT_COLUMNS} FROM project_knowledge WHERE id=?1"),
                [&id],
                row_to_entry,
            )
            .map_err(|e| format!("读取项目知识失败: {e}"))?;
        tx.commit().map_err(|e| format!("提交事务失败: {e}"))?;
        Ok(entry)
    })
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
    if id.trim().is_empty() {
        return Err("知识ID不能为空".into());
    }
    db.with_conn_mut(|conn| {
        let affected = conn
            .execute("DELETE FROM project_knowledge WHERE id=?1", [id])
            .map_err(|e| format!("删除项目知识失败: {e}"))?;
        Ok(affected > 0)
    })
}

// ─── 导出 / 导入（压缩包）───────────────────────────────────

/// 导出/导入的条数上限：知识库是"少量高价值事实"，压缩包也不该无限大。
/// 导入超过上限直接拒绝（不静默截断——截断会让用户以为导全了）。
pub const EXPORT_MAX_ENTRIES: usize = 500;
/// 压缩包文件大小上限（导入时校验；防大文件/解压炸弹 DoS）
pub const IMPORT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// 压缩包内的权威数据文件名（导入只认它；同目录下的 .md 仅供人阅读）
const IMPORT_JSON_NAME: &str = "knowledge.json";

/// 导出文件里的一条知识（压缩包内的 JSON 格式；时间字段仅供阅读/追溯）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExportedKnowledge {
    pub kind: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// 导入结果（回前端展示：新增 / 更新 / 跳过 与失败原因）
#[derive(Debug, Clone, serde::Serialize)]
pub struct KnowledgeImportResult {
    pub inserted: usize,
    pub updated: usize,
    pub skipped: usize,
    /// 跳过条目的原因（只保留前几条，避免长列表刷屏）
    pub errors: Vec<String>,
}

/// 导出为 zip 字节流：`knowledge.json`（权威数据）+ 每条一个 `.md`（便于人在
/// 资源管理器里直接阅读；文件名用 ASCII 序号避免中文编码问题，标题写在正文首行）。
/// 返回 (zip 字节, 导出条数)。
pub fn export_zip(db: &Database, project_id: &str) -> Result<(Vec<u8>, usize), String> {
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    let entries = list(db, project_id, None)?;
    let exported: Vec<ExportedKnowledge> = entries
        .iter()
        .map(|e| ExportedKnowledge {
            kind: e.kind.clone(),
            title: e.title.clone(),
            content: e.content.clone(),
            source: e.source.clone(),
            created_at: e.created_at.clone(),
            updated_at: e.updated_at.clone(),
        })
        .collect();
    let json = serde_json::to_vec_pretty(&exported)
        .map_err(|e| format!("序列化知识库失败: {e}"))?;

    let mut out = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(Cursor::new(&mut out));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file(IMPORT_JSON_NAME, options)
            .map_err(|e| format!("创建压缩包条目失败: {e}"))?;
        zip.write_all(&json)
            .map_err(|e| format!("写入压缩包失败: {e}"))?;
        for (index, entry) in exported.iter().enumerate() {
            let dir = if KINDS.contains(&entry.kind.as_str()) { entry.kind.as_str() } else { "note" };
            let name = format!("{}/{:03}.md", dir, index + 1);
            zip.start_file(name, options)
                .map_err(|e| format!("创建压缩包条目失败: {e}"))?;
            let body = format!("# {}\n\n{}", entry.title, entry.content);
            zip.write_all(body.as_bytes())
                .map_err(|e| format!("写入压缩包失败: {e}"))?;
        }
        zip.finish().map_err(|e| format!("完成压缩包失败: {e}"))?;
    }
    let count = exported.len();
    Ok((out, count))
}

/// 从 zip 导入：只读 `knowledge.json`，按 **(kind, title)** 去重写入——
/// 与 AI 的 upsert 语义一致：同一事实更新内容，不同事实新增；已有但压缩包里
/// 没有的条目**不删除**（导入是合并，不是覆盖）。
pub fn import_zip(
    db: &Database,
    project_id: &str,
    bytes: &[u8],
) -> Result<KnowledgeImportResult, String> {
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    if bytes.len() as u64 > IMPORT_MAX_BYTES {
        return Err(format!(
            "压缩包过大（{} MB，上限 {} MB）",
            bytes.len() / (1024 * 1024),
            IMPORT_MAX_BYTES / (1024 * 1024)
        ));
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| format!("不是有效的 ZIP 压缩包: {e}"))?;

    let mut json_bytes: Option<Vec<u8>> = None;
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .map_err(|e| format!("读取压缩包条目失败: {e}"))?;
        let name = file
            .name()
            .map_err(|e| format!("读取压缩包条目名失败: {e}"))?
            .replace('\\', "/");
        let is_json = name.eq_ignore_ascii_case(IMPORT_JSON_NAME)
            || name.to_ascii_lowercase().ends_with(&format!("/{IMPORT_JSON_NAME}"));
        if !is_json {
            continue;
        }
        if file.size() > IMPORT_MAX_BYTES {
            return Err(format!("{IMPORT_JSON_NAME} 过大"));
        }
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|e| format!("读取 {IMPORT_JSON_NAME} 失败: {e}"))?;
        json_bytes = Some(buf);
        break;
    }
    let Some(json_bytes) = json_bytes else {
        return Err(format!(
            "压缩包内缺少 {IMPORT_JSON_NAME}（不是 Nexus 知识库导出文件？）"
        ));
    };
    let items: Vec<ExportedKnowledge> = serde_json::from_slice(&json_bytes)
        .map_err(|e| format!("{IMPORT_JSON_NAME} 解析失败: {e}"))?;
    if items.len() > EXPORT_MAX_ENTRIES {
        return Err(format!(
            "压缩包条目过多（{} 条，上限 {EXPORT_MAX_ENTRIES} 条）",
            items.len()
        ));
    }

    let mut result = KnowledgeImportResult {
        inserted: 0,
        updated: 0,
        skipped: 0,
        errors: Vec::new(),
    };
    for item in items {
        let kind = item.kind.trim().to_string();
        let title = item.title.trim().to_string();
        // 来源只保留 ai / user 两档（其它值按用户导入处理）
        let source = if item.source.trim() == "ai" { "ai" } else { "user" };
        let existed = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) > 0 FROM project_knowledge \
                     WHERE project_id=?1 AND kind=?2 AND title=?3",
                    params![project_id, kind, title],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|e| format!("查询已有条目失败: {e}"))
            })
            .unwrap_or(false);
        match upsert(db, project_id, &kind, &title, &item.content, source) {
            Ok(_) => {
                if existed {
                    result.updated += 1;
                } else {
                    result.inserted += 1;
                }
            }
            Err(e) => {
                result.skipped += 1;
                if result.errors.len() < 5 {
                    result.errors.push(format!("「{}」: {}", item.title, e));
                }
            }
        }
    }
    Ok(result)
}

/// 生成注入用的**目录摘要**（会话提示里每轮动态注入的内容）。
///
/// 覆盖**全部条目**（项目本身有 `MAX_ENTRIES_PER_PROJECT` 封顶）：前 `brief_items` 条
/// 带一句结论，其余只列标题。空库返回空串（空串不贡献上下文，见 dsh 的 PromptContext 语义）。
///
/// 三级降级，保证单份目录不超过 `DIGEST_MAX_CHARS`：
/// ① 前 N 条带摘要；② 超预算则全部只列标题（标题截到 `DIGEST_TITLE_CHARS`）；
/// ③ 仍超则按预算逐条放，末尾显式写"另有 N 条未列出"。
pub fn context_digest(
    db: &Database,
    project_id: &str,
    brief_items: usize,
) -> Result<String, String> {
    let entries = db.with_conn(|conn| {
        query_entries(conn, project_id, None, MAX_ENTRIES_PER_PROJECT)
    })?;
    if entries.is_empty() {
        return Ok(String::new());
    }
    let header = "## 项目知识库（Nexus 自动注入）\n\
                  以下为本项目历史会话积累的事实目录。相关时用 get_project_knowledge 读取详情；\
                  若与实际观察冲突，以实际为准。\n";

    // ① 前 N 条带摘要，其余只列标题
    let brief_limit = brief_items.min(entries.len());
    let with_briefs: Vec<String> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| digest_line(e, i < brief_limit, MAX_TITLE_CHARS))
        .collect();
    if digest_fits(header, &with_briefs) {
        return Ok(join_digest(header, &with_briefs));
    }

    // ② 超预算：丢掉全部摘要（摘要是大头），标题截短后重试
    let titles_only: Vec<String> = entries
        .iter()
        .map(|e| digest_line(e, false, DIGEST_TITLE_CHARS))
        .collect();
    if digest_fits(header, &titles_only) {
        return Ok(join_digest(header, &titles_only));
    }

    // ③ 仍超：按字符预算逐条放，末尾显式说明剩下多少条（不静默截断）
    let budget = DIGEST_MAX_CHARS
        .saturating_sub(header.chars().count())
        .saturating_sub(DIGEST_FOOTER_RESERVE);
    let mut text = String::new();
    let mut listed = 0usize;
    for line in &titles_only {
        let extra = line.chars().count() + usize::from(!text.is_empty());
        if text.chars().count() + extra > budget {
            break;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(line);
        listed += 1;
    }
    let rest = entries.len().saturating_sub(listed);
    if rest > 0 {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "- …另有 {rest} 条未列出（用 get_project_knowledge 查询）"
        ));
    }
    Ok(format!("{header}{text}\n"))
}

/// 截断列表时给尾部说明预留的字符数
const DIGEST_FOOTER_RESERVE: usize = 60;

fn digest_fits(header: &str, lines: &[String]) -> bool {
    let body: usize = lines.iter().map(|l| l.chars().count() + 1).sum();
    header.chars().count() + body <= DIGEST_MAX_CHARS
}

fn join_digest(header: &str, lines: &[String]) -> String {
    let mut out = String::from(header);
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// 一行目录：`- [kind] 标题：首行摘要（更新于 YYYY-MM-DD）`；`with_brief=false` 时省掉摘要。
///
/// 日期只到**天**，所以同一天内的正文修订不会改变目录文本——dsh 按内容比较快照，
/// 这样更新条目不会凭空多一份注入。
fn digest_line(entry: &ProjectKnowledge, with_brief: bool, title_max: usize) -> String {
    let updated = entry.updated_at.get(0..10).unwrap_or(&entry.updated_at);
    let mut title: String = entry.title.chars().take(title_max).collect();
    if title.chars().count() < entry.title.chars().count() {
        title.push('…');
    }
    if !with_brief {
        return format!("- [{}] {}（更新于 {}）", entry.kind, title, updated);
    }
    let brief: String = entry
        .content
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(DIGEST_CONTENT_CHARS)
        .collect();
    format!("- [{}] {}：{}（更新于 {}）", entry.kind, title, brief, updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Database {
        let conn = Connection::open_in_memory().expect("内存库");
        init(&conn);
        Database::from_connection(conn)
    }

    fn init(conn: &Connection) {
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO projects (id, name) VALUES ('p1', 'P');
             CREATE TABLE project_knowledge (
                 id TEXT PRIMARY KEY,
                 project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                 kind TEXT NOT NULL DEFAULT 'note',
                 title TEXT NOT NULL,
                 content TEXT NOT NULL,
                 source TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL DEFAULT (datetime('now')),
                 updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                 UNIQUE(project_id, kind, title)
             );",
        )
        .expect("建测试表");
    }

    #[test]
    fn upsert_updates_same_fact_and_inserts_new() {
        let db = test_db();
        let first = upsert(&db, "p1", "dependency", "MySQL 需先启动", "本项目依赖本机 3307 的 MySQL", "ai")
            .expect("首次写入");
        // 同 kind+title：更新而不是新增
        let second = upsert(&db, "p1", "dependency", "MySQL 需先启动", "本项目依赖本机 3307 的 MySQL（先启动再起 API）", "ai")
            .expect("更新");
        assert_eq!(first.id, second.id);
        assert!(second.content.contains("先启动再起 API"));
        let all = list(&db, "p1", None).expect("列出");
        assert_eq!(all.len(), 1);
    }

    /// 界面「编辑」必须按 id 更新：改标题后条目数不变、原 id 保留；
    /// 撞上同项目同类别下已有条目的标题时拒绝（不覆盖别人的条目）。
    #[test]
    fn update_by_id_renames_in_place_and_rejects_conflicts() {
        let db = test_db();
        let a = upsert(&db, "p1", "note", "旧标题", "内容 A", "ai").expect("写入 A");
        let b = upsert(&db, "p1", "note", "另一条", "内容 B", "ai").expect("写入 B");

        // 改标题：仍是同一条（不新增）
        let renamed = update(&db, "p1", &a.id, "pitfall", "新标题", "内容 A2", "user")
            .expect("按 id 更新");
        assert_eq!(renamed.id, a.id, "编辑必须保留原 id");
        assert_eq!(renamed.title, "新标题");
        assert_eq!(renamed.kind, "pitfall");
        let all = list(&db, "p1", None).unwrap();
        assert_eq!(all.len(), 2, "改标题不应新增条目");
        assert!(!all.iter().any(|e| e.title == "旧标题"), "旧标题应消失");

        // 改成另一条已占用的 (kind,title) → 拒绝
        let err = update(&db, "p1", &a.id, "note", "另一条", "x", "user").expect_err("冲突必须拒绝");
        assert!(err.contains("已存在同名条目"), "错误要说明冲突: {err}");
        assert_eq!(list(&db, "p1", None).unwrap().len(), 2);

        // 别的项目 / 不存在的 id → 拒绝
        db.with_conn_mut(|conn| {
            conn.execute("INSERT INTO projects (id, name) VALUES ('p2', 'P2')", [])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .unwrap();
        assert!(update(&db, "p2", &a.id, "note", "x", "y", "user").is_err(), "跨项目编辑必须拒绝");
        assert!(update(&db, "p1", "missing", "note", "x", "y", "user").is_err(), "不存在的 id");
        let _ = b;
    }

    #[test]
    fn validates_kind_title_content_and_project() {
        let db = test_db();
        assert!(upsert(&db, "p1", "unknown", "t", "c", "ai").is_err(), "非法 kind");
        assert!(upsert(&db, "p1", "note", "", "c", "ai").is_err(), "空标题");
        assert!(upsert(&db, "p1", "note", "t", "  ", "ai").is_err(), "空内容");
        assert!(upsert(&db, "missing", "note", "t", "c", "ai").is_err(), "项目不存在");
        assert!(
            upsert(&db, "p1", "note", &"x".repeat(MAX_TITLE_CHARS + 1), "c", "ai").is_err(),
            "超长标题"
        );
        assert!(
            upsert(&db, "p1", "note", "t", &"y".repeat(MAX_CONTENT_CHARS + 1), "ai").is_err(),
            "超长内容"
        );
    }

    #[test]
    fn list_filters_by_query_and_delete_works() {
        let db = test_db();
        let a = upsert(&db, "p1", "dependency", "Redis 缓存", "启动前需要 Redis 6379", "ai").unwrap();
        upsert(&db, "p1", "pitfall", "构建先删 dist", "否则旧文件残留", "ai").unwrap();
        let hit = list(&db, "p1", Some("redis")).expect("搜索");
        assert_eq!(hit.len(), 1, "标题/内容包含匹配且大小写不敏感？实际按 SQLite LIKE 默认");
        assert_eq!(hit[0].title, "Redis 缓存");
        assert!(delete(&db, &a.id).expect("删除"));
        assert!(!delete(&db, &a.id).expect("重复删除返回 false"));
        assert_eq!(list(&db, "p1", None).unwrap().len(), 1);
    }

    #[test]
    fn digest_is_empty_for_empty_project_and_lists_entries_otherwise() {
        let db = test_db();
        assert_eq!(context_digest(&db, "p1", DIGEST_BRIEF_ITEMS).unwrap(), "", "空库不注入");
        upsert(&db, "p1", "startup", "先起 MySQL", "再起 API 服务", "ai").unwrap();
        let text = context_digest(&db, "p1", DIGEST_BRIEF_ITEMS).unwrap();
        assert!(text.contains("[startup] 先起 MySQL"));
        assert!(text.contains("再起 API 服务"));
    }

    /// 目录必须覆盖**全部**条目（条数不再设上限），只有摘要条数受 `brief_items` 限制。
    #[test]
    fn digest_lists_every_entry_and_limits_briefs() {
        let db = test_db();
        for i in 0..40 {
            upsert(
                &db,
                "p1",
                "note",
                &format!("条目{i:02}"),
                &format!("结论{i}"),
                "ai",
            )
            .expect("写入");
        }
        let text = context_digest(&db, "p1", 5).unwrap();
        for i in 0..40 {
            assert!(text.contains(&format!("条目{i:02}")), "第 {i} 条不在目录里:\n{text}");
        }
        let brief_lines = text.lines().filter(|l| l.contains('：')).count();
        assert_eq!(brief_lines, 5, "只有前 5 条带摘要:\n{text}");
        assert!(text.chars().count() < DIGEST_MAX_CHARS);
    }

    /// 满额（100 条）且标题都很长时，目录必须仍受字符预算约束，并显式说明未列出的条数。
    #[test]
    fn digest_stays_within_budget_at_full_capacity() {
        let db = test_db();
        for i in 0..MAX_ENTRIES_PER_PROJECT {
            let title = format!("{i:03}{}", "长".repeat(MAX_TITLE_CHARS - 3));
            upsert(&db, "p1", "note", &title, "内容", "ai").expect("写入");
        }
        let text = context_digest(&db, "p1", DIGEST_BRIEF_ITEMS).unwrap();
        assert!(
            text.chars().count() <= DIGEST_MAX_CHARS,
            "目录超预算: {} 字符",
            text.chars().count()
        );
        assert!(
            text.contains("另有") && text.contains("未列出"),
            "截断时必须显式说明，不能静默:\n{}",
            &text[text.len().saturating_sub(200)..]
        );
    }

    #[test]
    fn entry_cap_rejects_new_entries_but_allows_updates() {
        let db = test_db();
        for i in 0..MAX_ENTRIES_PER_PROJECT {
            upsert(&db, "p1", "note", &format!("条目{i}"), "内容", "ai").expect("写入");
        }
        let err = upsert(&db, "p1", "note", "超限", "内容", "ai").expect_err("超上限应拒绝");
        assert!(err.contains("上限"), "错误要说明原因: {err}");
        // 已存在条目的更新不受上限影响
        upsert(&db, "p1", "note", "条目0", "更新后的内容", "ai").expect("更新已有条目");
    }

    /// 导出 → 导入到另一个项目：新增计数正确；再次导入为更新；导入不删除现有条目。
    #[test]
    fn export_import_roundtrip_merges_by_fact() {
        let db = test_db();
        db.with_conn_mut(|conn| {
            conn.execute("INSERT INTO projects (id, name) VALUES ('p2', 'P2')", [])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .unwrap();
        upsert(&db, "p1", "dependency", "先启动 MySQL", "依赖 3307", "ai").unwrap();
        upsert(&db, "p1", "pitfall", "清 dist", "旧产物残留", "user").unwrap();

        let (bytes, count) = export_zip(&db, "p1").expect("导出");
        assert_eq!(count, 2);
        assert!(bytes.len() > 100, "zip 应有实际内容");

        let r1 = import_zip(&db, "p2", &bytes).expect("导入到 p2");
        assert_eq!((r1.inserted, r1.updated, r1.skipped), (2, 0, 0));
        assert_eq!(list(&db, "p2", None).unwrap().len(), 2);

        // 再次导入：同一 (kind,title) → 全部更新，不新增
        let r2 = import_zip(&db, "p2", &bytes).expect("再次导入");
        assert_eq!((r2.inserted, r2.updated, r2.skipped), (0, 2, 0));
        assert_eq!(list(&db, "p2", None).unwrap().len(), 2);

        // 导入是合并：压缩包里没有的本地条目保留
        upsert(&db, "p2", "note", "本地条目", "保留", "user").unwrap();
        let r3 = import_zip(&db, "p2", &bytes).expect("第三次导入");
        assert_eq!(r3.inserted, 0);
        assert_eq!(list(&db, "p2", None).unwrap().len(), 3);
    }

    #[test]
    fn import_rejects_invalid_archives() {
        let db = test_db();
        assert!(import_zip(&db, "p1", b"not a zip").is_err(), "非 zip 必须拒绝");
        // 合法 zip 但没有 knowledge.json
        let mut out = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut out));
            zip.start_file("readme.md", zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(b"hi").unwrap();
            zip.finish().unwrap();
        }
        let err = import_zip(&db, "p1", &out).expect_err("缺 knowledge.json 必须拒绝");
        assert!(err.contains("knowledge.json"), "错误要说明缺什么: {err}");
    }

    #[test]
    fn import_rejects_too_many_entries() {
        let db = test_db();
        let items: Vec<serde_json::Value> = (0..EXPORT_MAX_ENTRIES + 1)
            .map(|i| serde_json::json!({ "kind": "note", "title": format!("t{i}"), "content": "c" }))
            .collect();
        let json = serde_json::to_vec(&items).unwrap();
        let mut out = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut out));
            zip.start_file("knowledge.json", zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(&json).unwrap();
            zip.finish().unwrap();
        }
        let err = import_zip(&db, "p1", &out).expect_err("超上限必须拒绝");
        assert!(err.contains("条目过多"), "错误要说明原因: {err}");
    }

    #[test]
    fn import_skips_invalid_entries_and_reports_reasons() {
        let db = test_db();
        let items = serde_json::json!([
            { "kind": "note", "title": "合法", "content": "内容" },
            { "kind": "unknown", "title": "非法类别", "content": "内容" },
            { "kind": "note", "title": "", "content": "空标题" }
        ]);
        let json = serde_json::to_vec(&items).unwrap();
        let mut out = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut out));
            zip.start_file("knowledge.json", zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(&json).unwrap();
            zip.finish().unwrap();
        }
        let r = import_zip(&db, "p1", &out).expect("导入");
        assert_eq!(r.inserted, 1, "只导入合法条目");
        assert_eq!(r.skipped, 2, "非法条目跳过");
        assert!(!r.errors.is_empty(), "要带回跳过原因");
    }

    #[test]
    fn project_delete_cascades() {
        let db = test_db();
        upsert(&db, "p1", "note", "T", "C", "ai").unwrap();
        db.with_conn_mut(|conn| {
            conn.execute("DELETE FROM projects WHERE id='p1'", [])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .unwrap();
        assert_eq!(list(&db, "p1", None).unwrap().len(), 0, "项目删除后知识应级联删除");
    }
}
