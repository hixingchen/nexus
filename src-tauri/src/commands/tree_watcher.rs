//! 文件树实时刷新：前端把「当前展开的目录集合」同步给后端，由 [`TreeWatcher`] 换掉旧监听。
//!
//! 目录监听范围和 list_directory 同一套白名单（`open_verified_dir`）：不能因为只是想"听
//! 个变化"就绕过路径校验去监听任意目录（目录名本身就是可泄露的信息）。

use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

use crate::core::tree_watcher::{normalized_dir_key, TreeChangeSink, TreeDirsChanged};
use crate::AppState;

/// 用 `paths` 替换「文件树监听目录」集合（只监听这些目录的**直接子项**，不递归）。
///
/// 无效 / 不在白名单里的路径会被忽略（不报错：收起的目录可能刚好被删了，或因项目切换
/// 短暂不在白名单里；前端下次展开会重新 `list_directory`）。返回实际在监听的目录数。
#[tauri::command]
pub fn set_tree_watch_dirs(
    app: AppHandle,
    state: State<'_, AppState>,
    paths: Vec<String>,
) -> Result<usize, String> {
    let mut valid: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 上限保护：正常展开的目录远小于此；外部调用不能一次塞进成千上万个 watch
    for raw in paths.iter().take(256) {
        let path = raw.trim();
        if path.is_empty() {
            continue;
        }
        if !seen.insert(normalized_dir_key(path)) {
            continue;
        }
        match state.paths.open_verified_dir(&state.db, path) {
            Ok(_) => valid.push(path.to_string()),
            Err(e) => log::debug!("[nexus] 文件树监听忽略路径 {}: {}", path, e),
        }
    }
    let app_for_emit = app.clone();
    let sink: TreeChangeSink = Arc::new(move |ev: TreeDirsChanged| {
        if let Err(e) = app_for_emit.emit("tree-dir-changed", ev) {
            log::warn!("[nexus] 文件树变更事件发送失败（前端可能尚未注册监听）: {}", e);
        }
    });
    state.tree_watcher.set_dirs(&valid, sink)
}
