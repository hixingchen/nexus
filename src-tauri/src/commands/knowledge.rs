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

/// 标记知识条目为「刚核实」：只刷新 last_verified_at（不改内容/更新时间）。
/// 界面「已核实」按钮与 MCP `verify_project_knowledge` 都走这里。
#[tauri::command]
pub fn verify_project_knowledge(
    state: State<AppState>,
    project_id: String,
    id: String,
) -> Result<knowledge::ProjectKnowledge, String> {
    knowledge::verify(&state.db, &project_id, &id)
}

/// 预览「每轮注入给 AI 的目录摘要」：与 `/ai/knowledge` 用同一个 `context_digest`，
/// 让用户看到 AI 实际拿到的知识目录（含「待核实」标记与截断说明）。
#[tauri::command]
pub fn preview_project_knowledge_digest(
    state: State<AppState>,
    project_id: String,
) -> Result<String, String> {
    if project_id.trim().is_empty() {
        return Err("项目ID不能为空".into());
    }
    knowledge::context_digest(&state.db, &project_id, knowledge::DIGEST_BRIEF_ITEMS)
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
    // 句柄级复核（审计 S-09）：白名单校验 → 直接 std::fs::write 仍有「校验到使用」窗口。
    // 与 write_file 同口径：先拿到父目录句柄并核对真实路径，再「临时文件 + rename」。
    let p = std::path::Path::new(target);
    let parent = p.parent().ok_or_else(|| "导出路径无效".to_string())?;
    let name = p.file_name().ok_or_else(|| "导出路径无效".to_string())?;
    let (_parent_guard, real_parent) = state
        .paths
        .open_verified_dir(&state.db, &parent.to_string_lossy())?;
    let real_target = real_parent.join(name);
    let (bytes, count) = knowledge::export_zip(&state.db, &project_id)?;
    let tmp = real_target.with_file_name(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("写入导出文件失败: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, &real_target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入导出文件失败: {e}"));
    }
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
    // 打开对话框已登记父目录；读取按**句柄复核**走（审计 S-09：此前是 check 后裸读，
    // 存在校验→使用窗口）。文件长度也按实际读入字节再复核一次。
    let (file, _real) = state.paths.open_verified_file(&state.db, source)?;
    let meta = file.metadata().map_err(|e| format!("读取压缩包失败: {e}"))?;
    if meta.len() > knowledge::IMPORT_MAX_BYTES {
        return Err(format!(
            "压缩包过大（上限 {} MB）",
            knowledge::IMPORT_MAX_BYTES / (1024 * 1024)
        ));
    }
    let mut bytes = Vec::new();
    {
        use std::io::Read;
        file.take(knowledge::IMPORT_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("读取压缩包失败: {e}"))?;
    }
    if bytes.len() as u64 > knowledge::IMPORT_MAX_BYTES {
        return Err(format!(
            "压缩包过大（上限 {} MB）",
            knowledge::IMPORT_MAX_BYTES / (1024 * 1024)
        ));
    }
    knowledge::import_zip(&state.db, &project_id, &bytes)
}
