//! AI 规则（数据库管理）到 dsh 用户全局指令文件的同步。
//!
//! 为什么必须由 Nexus 做这一层：dsh 的用户全局指令入口是**固定文件**
//! `$DSH_HOME/AGENTS.md`（见 `@deepseek-ai/dsh-agent-instructions`，文件名不可配置），
//! 而 dsh 的文件工具默认 workspace-write 沙箱，AI 自己也写不到用户 home。
//! 所以数据库是唯一事实源，这里只负责把规则包进管理块落盘；块外内容（用户自有规则）
//! 原样保留，避免把用户手写的全局指令冲掉。

use std::path::{Path, PathBuf};

/// 内置默认规则：任何机器首次启动都由它播种（规则随 Nexus 分发，不依赖用户个人文件）。
pub const DEFAULT_RULES: &str = include_str!("../assets/ai-rules-default.md");

/// 规则正文上限（字节）。dsh 全局指令链预算 65536，给用户自有内容留余量。
pub const MAX_RULES_BYTES: usize = 32 * 1024;

/// 管理块标记：只替换这两行之间的内容。ASCII 固定串，避免与用户 Markdown 撞车。
pub const BEGIN_MARKER: &str = "<!-- nexus-ai-rules:begin -->";
pub const END_MARKER: &str = "<!-- nexus-ai-rules:end -->";
/// AI 追加经验规则的固定小节标题（`append_experience_rule` 找不到时自动补上）。
pub const EXPERIENCE_HEADER: &str = "## 经验规则（AI 可追加；修改需用户确认）";

const BLOCK_NOTICE: &str = "<!-- 本段由 Nexus 管理（设置 > AI 规则），块内修改会被覆盖；块外内容不受影响。\n     优先级：本段为基线规则；若与本文件其它内容或项目级 AGENTS.md/CLAUDE.md 冲突，以用户/项目规则为准。 -->";

/// 单条经验规则的长度上限（字符）：够写一条「遇到 X 就做 Y」，防止变成小作文。
const MAX_RULE_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub path: PathBuf,
    /// false = 内容没有变化，未写盘
    pub wrote: bool,
    pub bytes: usize,
}

/// 规则正文校验：不能带管理标记（会破坏同步），不能超过全局链路的余量上限。
pub fn validate_rules(content: &str) -> Result<(), String> {
    if content.contains(BEGIN_MARKER) || content.contains(END_MARKER) {
        return Err("规则正文不能包含 Nexus 管理标记（会破坏同步块）".into());
    }
    if content.len() > MAX_RULES_BYTES {
        return Err(format!(
            "规则过长（{} 字节，上限 {} 字节）；请先合并或删除旧规则",
            content.len(),
            MAX_RULES_BYTES
        ));
    }
    Ok(())
}

fn block_for(rules: &str) -> String {
    format!(
        "{BEGIN_MARKER}\n{BLOCK_NOTICE}\n\n{}\n\n{END_MARKER}",
        rules.trim()
    )
}

/// 把管理块合并进已有文件内容。
///
/// 规则为空 = 移除管理块（保留块外内容）；标记缺失/重复/顺序异常一律报错而不是猜——
/// 猜错的后果是覆盖用户手写的全局规则。
pub fn merge_managed_block(existing: &str, rules: &str) -> Result<String, String> {
    let rules = rules.trim();
    let has_rules = !rules.is_empty();
    let begins = existing.matches(BEGIN_MARKER).count();
    let ends = existing.matches(END_MARKER).count();
    match (begins, ends) {
        (0, 0) => {
            if !has_rules {
                return Ok(existing.to_string());
            }
            Ok(join_parts(
                existing.trim_end_matches('\n'),
                &block_for(rules),
                "",
            ))
        }
        (1, 1) => {
            let begin = existing.find(BEGIN_MARKER).expect("count checked");
            let end = existing.find(END_MARKER).expect("count checked");
            if end < begin {
                return Err(
                    "AGENTS.md 中的 Nexus 管理标记顺序异常（end 在 begin 之前），请手动修复"
                        .into(),
                );
            }
            let after = end + END_MARKER.len();
            let prefix = existing[..begin].trim_end_matches('\n');
            let suffix = existing[after..].trim_start_matches('\n');
            if !has_rules {
                return Ok(join_parts(prefix, "", suffix));
            }
            Ok(join_parts(prefix, &block_for(rules), suffix))
        }
        _ => Err(format!(
            "AGENTS.md 中的 Nexus 管理标记不完整或重复（begin={begins}，end={ends}），请手动修复后再试"
        )),
    }
}

/// 用两个空行分隔非空段落，统一以单个换行结尾——保证同样的输入反复同步得到同一结果。
fn join_parts(prefix: &str, block: &str, suffix: &str) -> String {
    let mut out = String::new();
    if !prefix.is_empty() {
        out.push_str(prefix);
    }
    if !block.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(block);
    }
    if !suffix.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(suffix);
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// 在「经验规则」小节的标题行之后插入一条判据。
///
/// 只接受单行：多行内容会把 Markdown 结构搅乱，也会让"一行可执行判据"的约束失效。
/// 去重按去掉 `- ` 前缀后的整行比较——重复追加是 AI 自动优化最常见的噪声。
pub fn append_experience_rule(content: &str, rule: &str) -> Result<String, String> {
    let rule = rule.trim();
    if rule.is_empty() {
        return Err("规则不能为空".into());
    }
    if rule.contains('\n') || rule.contains('\r') {
        return Err("规则必须是单行可执行判据（遇到 X 就做 Y）".into());
    }
    if rule.chars().count() > MAX_RULE_CHARS {
        return Err(format!(
            "单条规则过长（{} 字符，上限 {}）",
            rule.chars().count(),
            MAX_RULE_CHARS
        ));
    }
    let body = rule.trim_start_matches("- ").trim().to_string();
    if content
        .lines()
        .any(|line| line.trim().trim_start_matches("- ").trim() == body)
    {
        return Err(format!("已有相同判据，未追加：{body}"));
    }
    let line = format!("- {body}");

    let mut out = content.trim_end().to_string();
    match out.find(EXPERIENCE_HEADER) {
        Some(pos) => {
            let after_header = pos + EXPERIENCE_HEADER.len();
            let insert_at = out[after_header..]
                .find('\n')
                .map(|offset| after_header + offset)
                .unwrap_or(out.len());
            out.insert_str(insert_at, &format!("\n{line}"));
        }
        None => {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(EXPERIENCE_HEADER);
            out.push('\n');
            out.push_str(&line);
        }
    }
    out.push('\n');
    validate_rules(&out)?;
    Ok(out)
}

/// 把规则写进指定 dsh home 下的 `AGENTS.md`（测试用这个入口，不碰真实 home）。
pub fn sync_to_dir(dir: &Path, rules: &str) -> Result<SyncOutcome, String> {
    validate_rules(rules)?;
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("创建 dsh 目录失败（{}）: {}", dir.display(), e))?;
    let path = dir.join("AGENTS.md");
    // dsh 的读取会跟随末段符号链接；如果用户把 AGENTS.md 链到自己的规则文件，
    // 这里写管理块会**穿透链接改到目标文件**。宁可拒绝同步并说清原因。
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "{} 是符号链接，Nexus 不会写入（避免改到链接目标）；请改成普通文件后再同步",
                path.display()
            ));
        }
    }
    let existing = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("读取 {} 失败: {}", path.display(), e)),
    };
    let merged = merge_managed_block(&existing, rules)?;
    if merged == existing {
        return Ok(SyncOutcome {
            path,
            wrote: false,
            bytes: merged.len(),
        });
    }
    let tmp = dir.join(format!("AGENTS.md.nexus-tmp-{}", std::process::id()));
    std::fs::write(&tmp, &merged)
        .map_err(|e| format!("写临时文件失败（{}）: {}", tmp.display(), e))?;
    // Windows 的 rename 走 MoveFileExW + REPLACE_EXISTING，目标存在也能原子替换
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入 {} 失败: {}", path.display(), e));
    }
    Ok(SyncOutcome {
        path,
        wrote: true,
        bytes: merged.len(),
    })
}

/// 同步到真实 dsh home（`DSH_HOME` 优先，默认 `%USERPROFILE%/.dsh`）。
pub fn sync_rules_to_dsh(rules: &str) -> Result<SyncOutcome, String> {
    let dir = crate::core::ai::dsh_storage_dir()
        .ok_or_else(|| "无法定位 dsh 存储目录（USERPROFILE / DSH_HOME 均不可用）".to_string())?;
    sync_to_dir(&dir, rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nexus_ai_rules_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn merge_inserts_block_and_preserves_user_content() {
        let user = "# 我的规则\n\n- 用户自有内容\n";
        let merged = merge_managed_block(user, "规则 A\n规则 B").expect("合并");
        assert!(merged.starts_with("# 我的规则\n\n- 用户自有内容\n\n"), "{}", merged);
        assert!(merged.contains(BEGIN_MARKER));
        assert!(merged.contains("规则 A"));
        assert!(merged.ends_with(&format!("{END_MARKER}\n")));
        // 幂等：同样的规则再合并一次不应变化
        assert_eq!(merge_managed_block(&merged, "规则 A\n规则 B").unwrap(), merged);
    }

    #[test]
    fn merge_replaces_block_and_keeps_outside_content() {
        let merged = merge_managed_block("前\n", "旧规则").unwrap();
        let second = merge_managed_block(&merged, "新规则").unwrap();
        assert!(!second.contains("旧规则"));
        assert!(second.contains("新规则"));
        assert!(second.starts_with("前\n\n"), "{}", second);
    }

    #[test]
    fn merge_empty_rules_removes_block_only() {
        let merged = merge_managed_block("前\n", "旧规则").unwrap();
        let removed = merge_managed_block(&merged, "").unwrap();
        assert!(!removed.contains(BEGIN_MARKER));
        assert_eq!(removed, "前\n");
        // 没有块时移除是空操作
        assert_eq!(merge_managed_block("前\n", "").unwrap(), "前\n");
    }

    #[test]
    fn merge_rejects_malformed_markers() {
        assert!(merge_managed_block(&format!("{BEGIN_MARKER}\nbody"), "x").is_err());
        assert!(merge_managed_block(
            &format!("{BEGIN_MARKER}\nbody\n{END_MARKER}\n{END_MARKER}"),
            "x"
        )
        .is_err());
        assert!(merge_managed_block(
            &format!("{END_MARKER}\nbody\n{BEGIN_MARKER}"),
            "x"
        )
        .is_err());
    }

    #[test]
    fn append_rule_creates_section_and_rejects_duplicates() {
        let added = append_experience_rule("规则正文\n", "遇到陈旧实例先确认进程").unwrap();
        assert!(added.contains(EXPERIENCE_HEADER));
        assert!(added.contains("- 遇到陈旧实例先确认进程"));
        // 重复（含 `- ` 前缀差异）直接拒绝
        assert!(append_experience_rule(&added, "遇到陈旧实例先确认进程").is_err());
        assert!(append_experience_rule(&added, "- 遇到陈旧实例先确认进程").is_err());
    }

    #[test]
    fn append_rule_inserts_after_existing_header() {
        let base = format!("正文\n\n{EXPERIENCE_HEADER}\n- 旧规则\n\n## 其它\n");
        let added = append_experience_rule(&base, "新规则").unwrap();
        let exp = added.find(EXPERIENCE_HEADER).unwrap();
        let old = added.find("- 旧规则").unwrap();
        let new = added.find("- 新规则").unwrap();
        assert!(exp < new && new < old, "{}", added);
    }

    #[test]
    fn append_rule_rejects_multiline_and_oversize() {
        assert!(append_experience_rule("x", "第一行\n第二行").is_err());
        assert!(append_experience_rule("x", &"a".repeat(MAX_RULE_CHARS + 1)).is_err());
    }

    #[test]
    fn validate_rejects_markers_and_oversize() {
        assert!(validate_rules(&format!("{BEGIN_MARKER}")).is_err());
        assert!(validate_rules(&"a".repeat(MAX_RULES_BYTES + 1)).is_err());
        assert!(validate_rules("正常规则").is_ok());
    }

    #[test]
    fn sync_to_dir_writes_once_and_keeps_user_text() {
        let dir = temp_dir("sync");
        std::fs::write(dir.join("AGENTS.md"), "用户内容\n").unwrap();
        let first = sync_to_dir(&dir, "规则 A").expect("同步");
        assert!(first.wrote);
        let content = std::fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(content.starts_with("用户内容\n\n"));
        assert!(content.contains("规则 A"));
        let second = sync_to_dir(&dir, "规则 A").expect("再次同步");
        assert!(!second.wrote, "内容未变不应重复写盘");
        let third = sync_to_dir(&dir, "").expect("清空规则");
        assert!(third.wrote);
        assert_eq!(
            std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(),
            "用户内容\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_rules_are_valid_and_have_experience_section() {
        validate_rules(DEFAULT_RULES).expect("内置默认规则必须可同步");
        assert!(DEFAULT_RULES.contains(EXPERIENCE_HEADER));
    }
}
