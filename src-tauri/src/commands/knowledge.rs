//! 项目知识库的界面命令（查看 / 编辑 / 删除）。
//!
//! 用户在界面里纠正 AI 积累的知识：AI 写入 source=`ai`，这里手工编辑写入
//! source=`user`（同一事实被用户改过后，再次 upsert 会更新内容并保留新来源）。
//! 知识的注入（会话提示）由 MCP 会话服务直接读库，不经过这些命令。

use tauri::State;

use crate::core::knowledge::{self, ProjectKnowledge};
use crate::AppState;

/// 列出项目知识（按更新时间倒序；query 为空 = 全部）
#[tauri::command]
pub fn list_project_knowledge(
    state: State<AppState>,
    project_id: String,
    query: Option<String>,
) -> Result<Vec<ProjectKnowledge>, String> {
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    knowledge::list(&state.db, &project_id, query.as_deref())
}

/// 新增 / 更新一条知识。
///
/// - 传了 `id`（界面「编辑」）：按 id 更新原条目，允许改标题/类别，不会新增；
/// - 不传 `id`（新增）：按 kind + title 去重写入。
#[tauri::command]
pub fn upsert_project_knowledge(
    state: State<AppState>,
    project_id: String,
    kind: String,
    title: String,
    content: String,
    id: Option<String>,
) -> Result<ProjectKnowledge, String> {
    match id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => knowledge::update(&state.db, &project_id, id, &kind, &title, &content, "user"),
        None => knowledge::upsert(&state.db, &project_id, &kind, &title, &content, "user"),
    }
}

/// 删除一条知识
#[tauri::command]
pub fn delete_project_knowledge(state: State<AppState>, id: String) -> Result<(), String> {
    if !knowledge::delete(&state.db, &id)? {
        return Err("知识条目不存在（可能已被删除）".into());
    }
    Ok(())
}

/// 导出项目知识库为 zip 压缩包（用户经保存对话框选定的路径）；返回导出条数。
#[tauri::command]
pub fn export_project_knowledge(
    state: State<AppState>,
    project_id: String,
    path: String,
) -> Result<usize, String> {
    let target = path.trim();
    if target.is_empty() {
        return Err("导出路径不能为空".into());
    }
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    // 与模板导出同口径：保存对话框已把用户选择的父目录记入 confirmed_dirs；
    // 这里仍做白名单校验（被攻陷的 webview 不能凭空指定系统目录写文件）
    state.paths.check_write_path_allowed(&state.db, target)?;
    let (bytes, count) = knowledge::export_zip(&state.db, &project_id)?;
    std::fs::write(target, bytes).map_err(|e| format!("写入导出文件失败: {e}"))?;
    Ok(count)
}

/// 从 zip 压缩包导入项目知识库（合并语义：按 kind+title 更新/新增，不删除现有条目）。
#[tauri::command]
pub fn import_project_knowledge(
    state: State<AppState>,
    project_id: String,
    path: String,
) -> Result<knowledge::KnowledgeImportResult, String> {
    let source = path.trim();
    if source.is_empty() {
        return Err("导入路径不能为空".into());
    }
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    // 打开对话框已登记父目录；读取路径仍要过白名单（不能读任意路径做探测/读取）
    state.paths.check_path_allowed(&state.db, source)?;
    let meta = std::fs::metadata(source).map_err(|e| format!("读取压缩包失败: {e}"))?;
    if meta.len() > knowledge::IMPORT_MAX_BYTES {
        return Err(format!(
            "压缩包过大（上限 {} MB）",
            knowledge::IMPORT_MAX_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(source).map_err(|e| format!("读取压缩包失败: {e}"))?;
    knowledge::import_zip(&state.db, &project_id, &bytes)
}
