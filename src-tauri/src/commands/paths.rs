//! 兼容转发：白名单状态与规则已移到 core::paths（AppState 不再依赖 commands 类型）。
//! 保留本模块路径让既有 crate::commands::paths::… 引用照常解析。

pub use crate::core::paths::PathAllowlist;
pub(crate) use crate::core::paths::{
    dangerous_dir_reason, final_path_of_handle,
};
