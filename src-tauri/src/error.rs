//! 结构化错误（审计 ARCH：错误模型是「中文文案即协议」）。
//!
//! 既有命令绝大多数仍返回 `Result<T, String>`（中文文案要让用户看懂，不能删）。
//! 这里给**需要被前端 / MCP 按类型分支**的几类错误加一个带 `code` 的版本：
//! Tauri 的 reject 值从字符串变成 `{code, message}`；前端 `toMessage` 读 `message`
//! 展示、`errorCode` 读 `code` 做分支（不再靠 `.includes('…')` 猜文案）。
//!
//! 迁移策略：命令签名逐步从 `Result<T, String>` 换成 `Result<T, AppError>`；
//! `From<String>` / `From<&str>` 让旧式 `?` 与 `Err("…".into())` 自动转换（code 为
//! [`CODE_UNKNOWN`]），只有被分支解析的关键错误才显式 [`AppError::new`] 带上稳定 code。
//! 目前带 code 的错误：
//! - `project_not_found`：`get_project_detail`（前端据此确认"项目真没了"才清选中项目）；
//! - `build_cancelled`：`build_and_restart_service` / `build_and_start_service`
//!   （构建期间用户点了停止；前端据此提示"已停止构建"而不是红色报错）；
//! - `file_conflict`：`write_file`（磁盘版本被外部改过；前端提示"重新加载"而不是重试）。

use serde::Serialize;
use std::fmt;

/// 旧式字符串错误自动升级成 `AppError` 时使用的 code（表示没有细分类型）。
pub const CODE_UNKNOWN: &str = "error";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AppError {
    /// 稳定的机器可读错误码（snake_case，前端 / MCP 按它分支）
    pub code: String,
    /// 面向用户的说明（中文；展示与日志都用它）
    pub message: String,
}

impl AppError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        Self::new(CODE_UNKNOWN, message)
    }
}

impl From<&str> for AppError {
    fn from(message: &str) -> Self {
        Self::new(CODE_UNKNOWN, message)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_as_code_and_message() {
        let e = AppError::new("project_not_found", "项目不存在");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v, serde_json::json!({"code": "project_not_found", "message": "项目不存在"}));
    }

    #[test]
    fn legacy_string_errors_upgrade_with_unknown_code() {
        let from_string: AppError = "服务ID不能为空".to_string().into();
        assert_eq!(from_string.code, CODE_UNKNOWN);
        assert_eq!(from_string.message, "服务ID不能为空");
        let from_str: AppError = "出错了".into();
        assert_eq!(from_str.code, CODE_UNKNOWN);
        // `?` 能把 Result<_, String> 自动转成 Result<_, AppError>
        fn inner() -> Result<(), String> { Err("底层失败".into()) }
        fn outer() -> Result<(), AppError> { inner()?; Ok(()) }
        let e = outer().unwrap_err();
        assert_eq!(e, AppError::new(CODE_UNKNOWN, "底层失败"));
    }

    #[test]
    fn display_is_user_facing_message_only() {
        let e = AppError::new("file_conflict", "文件已被外部修改");
        assert_eq!(e.to_string(), "文件已被外部修改");
    }
}
