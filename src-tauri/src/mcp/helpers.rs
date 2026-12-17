//! MCP 协议辅助：Bearer 校验、参数解析、工具 schema 拼装、日志格式化/摘录。
//! 从 mcp.rs 拆出。
use super::*;

// ── 辅助 ──────────────────────────────────────────────────────

/// 请求是否带着本次会话的 Bearer token。
///
/// 端点在回环地址上，本机其它进程也可能连到；token 每次会话随机，只写进 dsh 的
/// 会话级 patch 文件。任何缺失/格式不符/值不匹配都一律拒绝，不暴露服务信息。
pub(super) fn bearer_matches(headers: &axum::http::HeaderMap, expected: &str) -> bool {
    let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    // 常量时间比较：回环上的时序攻击不现实（token 是每会话 64 hex 随机串），
    // 但比较凭据没有理由在第一个不同的字节就返回。长度不等直接失败不泄漏内容。
    let a = token.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(super) fn schema(value: Value) -> JsonObject {
    value.as_object().cloned().unwrap_or_default()
}

/// 单服务写工具的公共参数 schema。
pub(super) fn service_arg_schema(description: &str) -> JsonObject {
    schema(json!({
        "type": "object",
        "properties": {
            "service": { "type": "string", "description": description }
        },
        "required": ["service"],
        "additionalProperties": false
    }))
}

/// 环境变量名校验：空、含空白/等号/控制字符都会让 dotenv 解析歧义。
pub(super) fn validate_env_key(key: &str) -> Result<(), String> {
    if key.is_empty()
        || key.contains('=')
        || key.chars().any(|c| c.is_whitespace() || c == '\0')
    {
        return Err(format!(
            "环境变量名不合法（不能为空、不能含空白或等号）: {:?}",
            key
        ));
    }
    Ok(())
}

/// 把环境变量序列化回配置字符串。
///
/// 默认 dotenv（`KEY=VALUE` 每行，界面可读）；值里含换行时改用解析器同样支持的
/// JSON 对象格式，避免换行把一行拆成两行、下次解析直接报错。
pub(super) fn render_env_vars(env: &[(String, String)]) -> String {
    if env.iter().any(|(_, v)| v.contains('\n') || v.contains('\r')) {
        let obj: serde_json::Map<String, Value> = env
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        return Value::Object(obj).to_string();
    }
    env.iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn parse_args<T: serde::de::DeserializeOwned>(args: Option<JsonObject>) -> Result<T, String> {
    serde_json::from_value(Value::Object(args.unwrap_or_default()))
        .map_err(|e| format!("参数不合法: {}", e))
}

/// 日志快照 → 模型可读文本（手动 `get_service_logs`）。
pub(super) fn format_logs(
    service: &crate::models::Service,
    logs: &[std::sync::Arc<crate::core::logpipe::LogLine>],
    max_lines: usize,
) -> Value {
    let total = logs.len();
    let (lines, truncated) =
        recent_log_lines(logs, max_lines, LOG_TOOL_MAX_BYTES, LOG_TOOL_MAX_LINE_CHARS);
    json!({
        "ok": true,
        "service": { "id": service.id, "name": service.name },
        "lines": lines,
        "total_lines": total,
        "truncated": truncated,
    })
}

/// 取最近日志（从**最新**往前累计，保证截掉的是最老的行；单行过长再按字符截）。
///
/// 返回 `(lines, truncated)`；`truncated` 同时覆盖"丢了老行"和"单行被截断"两种形态。
pub(super) fn recent_log_lines(
    logs: &[std::sync::Arc<crate::core::logpipe::LogLine>],
    max_lines: usize,
    max_bytes: usize,
    max_line_chars: usize,
) -> (Vec<String>, bool) {
    let total = logs.len();
    let window_start = total.saturating_sub(max_lines);
    let mut kept_rev: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let mut line_clipped = false;
    for line in logs[window_start..].iter().rev() {
        let (rendered, clipped) = render_log_line(line, max_line_chars);
        line_clipped |= clipped;
        if bytes + rendered.len() > max_bytes && !kept_rev.is_empty() {
            break;
        }
        bytes += rendered.len() + 1;
        kept_rev.push(rendered);
    }
    kept_rev.reverse();
    let truncated = window_start > 0 || kept_rev.len() < total - window_start || line_clipped;
    (kept_rev, truncated)
}

/// 渲染一行日志（去 ANSI + 按字符截断 + 统一前缀），并报告是否发生了单行截断。
pub(super) fn render_log_line(
    line: &crate::core::logpipe::LogLine,
    max_line_chars: usize,
) -> (String, bool) {
    let text = strip_ansi(&line.text);
    let (text, clipped) = if text.chars().count() > max_line_chars {
        let clipped: String = text.chars().take(max_line_chars).collect();
        (format!("{}…[本行已截断]", clipped), true)
    } else {
        (text, false)
    };
    (format!("[{}] {} {}", line.timestamp, line.stream, text), clipped)
}

/// 错误摘录里每条错误行前/后各带几行上下文。
pub(super) const AUTO_LOG_CONTEXT_LINES: usize = 2;

/// 该行是否"像错误"（启发式，只用于失败日志摘录）。
///
/// 与前端日志面板（`src/utils/logFilter.ts`）同一口径：只认日志级别词、常见异常头与
/// Nexus 自己写的失败标记。宁可漏判（退回尾部），也不把正文里的普通单词误判成错误——
/// 摘录的代价是漏掉上下文，误判的代价是让模型盯着一行无关日志。
pub(super) fn is_error_log_line(line: &crate::core::logpipe::LogLine) -> bool {
    let text = strip_ansi(&line.text);
    // Nexus 自己的生命周期标记（`system` 流）：失败服务的日志靠它们解释原因
    if line.stream == "system" {
        return ["启动失败", "进程已退出", "退出码", "命令失败", "跟随失败", "无法唤醒", "构建失败", "端口"]
            .iter()
            .any(|marker| text.contains(marker));
    }
    const WORDS: &[&str] = &["error", "failed", "failure", "fatal", "panic", "critical", "severe"];
    const SUBSTRINGS: &[&str] = &[
        "exception",
        "traceback",
        "caused by",
        "address already in use",
        "eaddrinuse",
        "outofmemory",
        "stack trace",
        "connection refused",
        "unhandled",
        "segmentation fault",
    ];
    const ZH: &[&str] = &["错误", "异常", "失败", "拒绝", "无法", "超时"];
    WORDS.iter().any(|word| contains_ascii_word_ci(&text, word))
        || SUBSTRINGS.iter().any(|sub| contains_ascii_ci(&text, sub))
        || ZH.iter().any(|word| text.contains(word))
}

/// ASCII 大小写不敏感的子串匹配（非 ASCII 字节原样比较）。
pub(super) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_ascii_lowercase().contains(needle)
}

/// ASCII 大小写不敏感的"整词"匹配：前后不能紧挨字母/数字/下划线。
/// 避免把 `errors=0`、`terror` 这类正文词当成 ERROR 级别。
pub(super) fn contains_ascii_word_ci(haystack: &str, needle: &str) -> bool {
    let lower = haystack.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(pos) = lower[from..].find(needle) {
        let start = from + pos;
        let end = start + needle.len();
        let boundary = |c: char| !c.is_ascii_alphanumeric() && c != '_';
        let before_ok = lower[..start].chars().next_back().is_none_or(boundary);
        let after_ok = lower[end..].chars().next().is_none_or(boundary);
        if before_ok && after_ok {
            return true;
        }
        // 从下一个字符继续找（不能停在匹配起点，否则重叠匹配会漏）
        from = start + lower[start..].chars().next().map_or(1, char::len_utf8);
        if from >= lower.len() {
            break;
        }
    }
    false
}

/// 失败日志摘录：**优先**错误行 ± 上下文，没有错误行时退回最近 `max_lines` 行。
///
/// 为什么不是只取尾部：长日志里根因通常早于失败的尾部（真正的异常第一现场，
/// 后面是级联报错与退出码）。窗口之间/前后的省略都用 `…` 行明确标出，不静默丢行。
///
/// 返回 `(lines, truncated, mode)`：`mode` 是 `"excerpt"` 或 `"tail"`，让模型知道
/// 这份日志是摘录还是完整尾部（两者都用 `truncated` 表达"有内容没显示"）。
pub(super) fn recent_log_excerpt(
    logs: &[std::sync::Arc<crate::core::logpipe::LogLine>],
    max_lines: usize,
    max_bytes: usize,
    max_line_chars: usize,
) -> (Vec<String>, bool, &'static str) {
    let total = logs.len();
    if total == 0 {
        return (Vec::new(), false, "tail");
    }
    let hits: Vec<usize> = logs
        .iter()
        .enumerate()
        .filter(|(_, line)| is_error_log_line(line))
        .map(|(i, _)| i)
        .collect();
    if hits.is_empty() {
        let (lines, truncated) = recent_log_lines(logs, max_lines, max_bytes, max_line_chars);
        return (lines, truncated, "tail");
    }

    // 合并重叠/相邻窗口，避免多个相邻错误把同一段上下文重复输出
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &hit in &hits {
        let start = hit.saturating_sub(AUTO_LOG_CONTEXT_LINES);
        let end = (hit + AUTO_LOG_CONTEXT_LINES).min(total - 1);
        match windows.last_mut() {
            Some(last) if start <= last.1 + 1 => last.1 = last.1.max(end),
            _ => windows.push((start, end)),
        }
    }

    let mut out: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let mut omitted = false;
    let mut line_clipped = false;
    let mut next_expected = 0usize;
    'windows: for (start, end) in windows {
        if start > next_expected {
            let count = start - next_expected;
            let marker = if out.is_empty() {
                format!("…（前 {} 行未摘录）", count)
            } else {
                format!("…（省略 {} 行）", count)
            };
            // 省略标记本身也占一行/一段字节：预算连它都放不下时直接收尾
            if out.len() >= max_lines || (bytes + marker.len() + 1 > max_bytes && !out.is_empty()) {
                omitted = true;
                break;
            }
            bytes += marker.len() + 1;
            out.push(marker);
            omitted = true;
        }
        for (index, line) in logs.iter().enumerate().take(end + 1).skip(start) {
            if out.len() >= max_lines {
                omitted = true;
                break 'windows;
            }
            let (rendered, clipped) = render_log_line(line, max_line_chars);
            if bytes + rendered.len() > max_bytes && !out.is_empty() {
                omitted = true;
                break 'windows;
            }
            bytes += rendered.len() + 1;
            out.push(rendered);
            line_clipped |= clipped;
            next_expected = index + 1;
        }
    }
    if next_expected < total {
        let count = total - next_expected;
        let marker = format!("…（其后 {} 行未摘录）", count);
        if out.len() < max_lines && bytes + marker.len() < max_bytes {
            out.push(marker);
        }
        omitted = true;
    }
    (out, omitted || line_clipped, "excerpt")
}

/// 去掉 ANSI 转义序列（CSI 与常见双字符序列；OSC 也按终止符跳过）。
pub(super) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                // CSI：参数字节 + 终止字节 0x40..=0x7E
                for c2 in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c2) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC：以 BEL 或 ESC \ 结束
                while let Some(c2) = chars.next() {
                    if c2 == '\u{07}' {
                        break;
                    }
                    if c2 == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // 双字符转义（ESC + 一个字符）：第一个字符本身丢弃
            Some(other) if !other.is_ascii_alphabetic() && other != '(' && other != ')' => {
                chars.next();
            }
            Some(_) => {}
            None => {}
        }
    }
    out
}
