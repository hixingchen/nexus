//! 前后端契约测试（IPC 边界的字段名规则）。
//!
//! **规则（本文件是它的可执行说明）**：
//! - **响应 DTO 一律 snake_case**：字段名与 Rust/数据库列名一致，前端类型原样对应；
//! - **请求参数结构体一律 camelCase**（`#[serde(rename_all = "camelCase")]`）：与 Tauri 的
//!   命令参数约定一致（`tauri-macros` 默认 `ArgumentCase::Camel`），前端传 `projectId`。
//!
//! 为什么要有这层测试：前后端类型是**手工双重声明**，把某个响应结构体改名（或误加/误删
//! `rename_all`）不会有任何编译或类型错误，前端只会在运行时拿到 `undefined`——
//! 这类故障在界面上表现为"某个字段莫名其妙是空的"，很难定位。这里把字段名钉住。

use crate::commands::ai::{AiMcpStatus, AiRunningSession, AiRuntimeStatus, AiStatus, DshVersionInfo};
use crate::commands::ai_rules::{AiRulesHistoryDetail, AiRulesHistoryItem, AiRulesView};
use crate::core::ai::DshProbe;
use crate::core::knowledge::{ExportedKnowledge, KnowledgeImportResult, ProjectKnowledge};
use crate::mcp::ServiceDraftPayload;
use crate::mcp_commands::NexusDataChanged;
use crate::core::runtime::{
    RuntimeExportResult, RuntimeFailure, RuntimeProgress, RuntimeSource, RuntimeTransferProgress,
    TransferKind,
};
use crate::commands::app::{AppPaths, OpenProjectsResult, OpenedProject};
use crate::commands::boot::{BootRunnerStatus, BootServiceStatus, BootToggleResult};
use crate::commands::editor::{FileEntry, HexPage, JarEntryContent, ReadFileResponse};
use crate::commands::fileops::{ConflictPolicy, PasteConflict, PasteFilesResult, PasteResponse};
use crate::commands::process::{
    DeleteResult, ProcessStatus, RunningService, ToolCommandLogBatchPayload,
    ToolCommandLogLine, ToolCommandResult,
};
use crate::commands::search::{SearchParams, SearchResponse, SearchResultItem};
use crate::commands::node::{
    NodeRuntimeStatus, NodeVersionIndex, NodeVersionInfo, NvmCommandResult, NvmInstallResult,
};
use crate::commands::service::{
    AddServiceParams, CreateServiceTemplateParams,
    UpdateServiceParams, UpdateServiceTemplateParams, UpdateServiceResult,
};
use crate::commands::template_io::ImportTemplatesResult;
use crate::commands::tools::{DetectedToolsResult, OpenToolUsage, SaveOpenToolParams};
use crate::core::file_watcher::{FileChange, FileChangeEvent};
use crate::core::jarfile::JarEntryInfo;
use crate::core::ports::{PortConflict, PortOccupant};
use crate::core::process::{FailedService, LogLine, ServiceLogBatchPayload};
use crate::models::{
    OpenTool, Project, ProjectDetail, Service, ServiceOpenToolBinding, ServiceTemplate, ToolCommand,
};

/// 取序列化后的字段名集合（排序，便于断言）
fn keys_of<T: serde::Serialize>(value: &T) -> Vec<String> {
    let v = serde_json::to_value(value).expect("序列化失败");
    let mut keys: Vec<String> = v.as_object().expect("DTO 应序列化为对象").keys().cloned().collect();
    keys.sort();
    keys
}

/// 取序列化后的 **字段 → 类型标签**（`null` / `bool` / `number` / `string` / `array` / `object`）。
///
/// 为什么光有 `keys_of` 不够（ARCH-27）：它只比对**字段名集合**，钉不住类型与可选性。
/// 实例：`RunningService.followed_log` 在 Rust 侧是 `Option<String>`，前端用
/// `?.followed_log ?? null` 把 undefined/null/字符串三种可能兜成同一种表现——若哪天它改成
/// 总是存在的 `String`（空串表示没跟随），字段名契约照样绿、TS 也绿，而右键菜单会拿空文件名渲染。
fn types_of<T: serde::Serialize>(value: &T) -> Vec<(String, &'static str)> {
    let v = serde_json::to_value(value).expect("序列化失败");
    let obj = v.as_object().expect("DTO 应序列化为对象");
    let mut out: Vec<(String, &'static str)> = obj
        .iter()
        .map(|(k, v)| (k.clone(), type_tag(v)))
        .collect();
    out.sort();
    out
}

fn type_tag(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

fn sorted(items: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = items.iter().map(|s| s.to_string()).collect();
    v.sort();
    v
}

#[test]
fn test_response_dtos_are_snake_case() {
    // AI 会话状态：前端 aiStore 直接读这些字段（cwd 用于判断归属项目）
    let status = AiStatus {
        running: true,
        url: None,
        pid: None,
        cwd: None,
        runtime: DshProbe {
            ready: true,
            source: None,
            node_version: None,
            version: None,
            problem: None,
        },
        mcp: AiMcpStatus {
            enabled: true,
            error: None,
        },
    };
    assert_eq!(keys_of(&status), sorted(&["running", "url", "pid", "cwd", "runtime", "mcp"]));
    // 运行时的子字段也是契约的一部分（面板据此决定给哪个按钮）
    assert_eq!(
        keys_of(&status.runtime),
        sorted(&["ready", "source", "node_version", "version", "problem"])
    );
    // MCP 工具服务状态：界面据此显示「AI 操作能力不可用」及原因
    assert_eq!(keys_of(&status.mcp), sorted(&["enabled", "error"]));
    // 「切换 AI 会话」列表：后端只回 cwd（项目名/状态由前端拼）
    let running = AiRunningSession { cwd: Some("D:/work/x".into()) };
    assert_eq!(keys_of(&running), sorted(&["cwd"]));

    // AI 规则（设置 > AI 规则）：内容 + 同步状态都要原样到前端；
    // history 列表的预览字段被截断展示，但字段名同样钉住。
    let rules = AiRulesView {
        content: "c".into(),
        auto_optimize: false,
        updated_at: "t".into(),
        effective_path: None,
        last_synced_at: "".into(),
        last_sync_error: "".into(),
    };
    assert_eq!(
        keys_of(&rules),
        sorted(&[
            "content",
            "auto_optimize",
            "updated_at",
            "effective_path",
            "last_synced_at",
            "last_sync_error"
        ])
    );
    let rules_history = AiRulesHistoryItem {
        id: 1,
        reason: "r".into(),
        source: "user".into(),
        created_at: "t".into(),
        preview: "p".into(),
    };
    assert_eq!(
        keys_of(&rules_history),
        sorted(&["id", "reason", "source", "created_at", "preview"])
    );
    let rules_history_detail = AiRulesHistoryDetail {
        id: 1,
        reason: "r".into(),
        source: "user".into(),
        created_at: "t".into(),
        content: "c".into(),
    };
    assert_eq!(
        keys_of(&rules_history_detail),
        sorted(&["id", "reason", "source", "created_at", "content"])
    );

    // 项目知识库：界面列表/编辑用的条目，字段与数据库列一致（snake_case）
    let knowledge = ProjectKnowledge {
        id: "k1".into(),
        project_id: "p1".into(),
        kind: "dependency".into(),
        title: "t".into(),
        content: "c".into(),
        source: "ai".into(),
        created_at: "t".into(),
        updated_at: "t".into(),
        last_verified_at: "t".into(),
    };
    assert_eq!(
        keys_of(&knowledge),
        sorted(&[
            "id",
            "project_id",
            "kind",
            "title",
            "content",
            "source",
            "created_at",
            "updated_at",
            "last_verified_at"
        ])
    );
    // 知识库导入结果（新增/更新/跳过计数 + 失败原因）
    let import_result = KnowledgeImportResult {
        inserted: 1,
        updated: 2,
        skipped: 0,
        errors: vec![],
    };
    assert_eq!(
        keys_of(&import_result),
        sorted(&["inserted", "updated", "skipped", "errors"])
    );
    // 「本轮注入」查看入口：与 /ai/knowledge 同源的全文 + 规则版本概要（只读展示）
    let rule_preview = crate::mcp::AiRulePreview {
        content_chars: 10,
        updated_at: "t".into(),
        last_synced_at: "t".into(),
        last_sync_error: String::new(),
        version_id: Some(1),
        version_created_at: "t".into(),
    };
    assert_eq!(
        keys_of(&rule_preview),
        sorted(&[
            "content_chars",
            "updated_at",
            "last_synced_at",
            "last_sync_error",
            "version_id",
            "version_created_at"
        ])
    );
    let injection = crate::mcp::AiInjectionPreview {
        project_id: "p".into(),
        project_name: "P".into(),
        scene: "s".into(),
        self_check: String::new(),
        knowledge: "k".into(),
        text: "t".into(),
        total_chars: 1,
        rules: rule_preview,
    };
    assert_eq!(
        keys_of(&injection),
        sorted(&[
            "project_id",
            "project_name",
            "scene",
            "self_check",
            "knowledge",
            "text",
            "total_chars",
            "rules"
        ])
    );
    // 导出压缩包内的 JSON 条目格式（不经 IPC，字段名保持 snake_case 便于人读）
    let exported = ExportedKnowledge {
        kind: "note".into(),
        title: "t".into(),
        content: "c".into(),
        source: "ai".into(),
        created_at: "t".into(),
        updated_at: "t".into(),
        last_verified_at: "t".into(),
    };
    assert_eq!(
        keys_of(&exported),
        sorted(&["kind", "title", "content", "source", "created_at", "updated_at", "last_verified_at"])
    );

    // AI 预填「添加服务」面板（`mcp-open-service-draft` 事件载荷）
    let draft = ServiceDraftPayload {
        project_id: "p1".into(),
        name: "web".into(),
        command: "npm run dev".into(),
        cwd: "C:\\p".into(),
        watch_paths: "".into(),
        watch_include: "*".into(),
        watch_exclude: "".into(),
        env_vars: "".into(),
        restart_mode: 3,
        show_file_tree: true,
        open_enabled: false,
        open_port: 0,
        build_command: String::new(),
        build_timeout_secs: crate::models::DEFAULT_BUILD_TIMEOUT_SECS,
    };
    assert_eq!(
        keys_of(&draft),
        sorted(&[
            "project_id",
            "name",
            "command",
            "cwd",
            "watch_paths",
            "watch_include",
            "watch_exclude",
            "env_vars",
            "restart_mode",
            "show_file_tree",
            "open_enabled",
            "open_port",
            "build_command",
            "build_timeout_secs"
        ])
    );

    // AI 改数据后的界面刷新事件（`nexus-data-changed`）
    let changed = NexusDataChanged {
        kind: "services".into(),
        project_id: Some("p1".into()),
        changed_ids: vec!["s1".into()],
    };
    assert_eq!(
        keys_of(&changed),
        sorted(&["kind", "project_id", "changed_ids"])
    );

    // AI（MCP）高危操作确认（`mcp-confirm-request` 事件载荷）：
    // 前端 `McpConfirmDialog` 直接读 `timeout_secs` 启动倒计时
    let confirm = crate::commands::mcp_confirm::ConfirmRequest {
        id: 1,
        title: "t".into(),
        detail: "d".into(),
        timeout_secs: 120,
    };
    assert_eq!(
        keys_of(&confirm),
        sorted(&["id", "title", "detail", "timeout_secs"])
    );

    // dsh 版本信息（面板「检查更新」）
    let info = DshVersionInfo {
        dsh_found: true,
        source: None,
        current: None,
        latest: None,
        outdated: false,
    };
    assert_eq!(
        keys_of(&info),
        sorted(&["dsh_found", "source", "current", "latest", "outdated"])
    );
    // 前端按字面量 'manual' 判断"不能代为升级"：序列化口径必须钉住
    let manual = DshVersionInfo {
        dsh_found: true,
        source: Some(crate::core::runtime::RuntimeSource::Manual),
        current: None,
        latest: None,
        outdated: false,
    };
    assert_eq!(
        serde_json::to_value(&manual).expect("序列化")["source"],
        "manual"
    );

    // AI 运行时状态（设置 > AI 运行时）
    let runtime_status = AiRuntimeStatus {
        ready: true,
        source: None,
        node_version: None,
        dsh_version: None,
        problem: None,
        size_bytes: 0,
        path: "p".into(),
        install_dir: "d".into(),
        has_manual: false,
        steps: Vec::new(),
    };
    assert_eq!(
        keys_of(&runtime_status),
        sorted(&[
            "ready", "source", "node_version", "dsh_version", "problem",
            "size_bytes", "path", "install_dir", "has_manual", "steps",
        ])
    );
    // `source` 的取值也是契约：前端按 `'manual'` 决定给「清除手动指定」还是「重新安装」
    assert_eq!(
        serde_json::to_value(RuntimeSource::Manual).unwrap(),
        serde_json::Value::String("manual".into()),
    );
    assert_eq!(
        serde_json::to_value(RuntimeSource::Private).unwrap(),
        serde_json::Value::String("private".into()),
    );

    // 安装进度（`ai-runtime-progress` 事件载荷）：界面按 step_index 高亮步骤条
    let progress = RuntimeProgress { step_index: 0, detail: "d".into(), downloaded: 0, total: 0 };
    assert_eq!(keys_of(&progress), sorted(&["step_index", "detail", "downloaded", "total"]));

    // 导出 / 导入进度（`ai-runtime-transfer-progress` 事件载荷）
    let transfer = RuntimeTransferProgress {
        kind: TransferKind::Export,
        phase: "打包".into(),
        detail: "d".into(),
        done: 1,
        total: 2,
    };
    assert_eq!(keys_of(&transfer), sorted(&["kind", "phase", "detail", "done", "total"]));
    // kind 的取值也是契约：前端按 'export' / 'import' 决定文案
    assert_eq!(
        serde_json::to_value(TransferKind::Export).unwrap(),
        serde_json::Value::String("export".into()),
    );
    assert_eq!(
        serde_json::to_value(TransferKind::Import).unwrap(),
        serde_json::Value::String("import".into()),
    );

    // 导出结果（`ai_runtime_export` 的返回值）：界面提示"导到哪、多大"
    let exported = RuntimeExportResult {
        path: "p".into(),
        bytes: 1,
        entries: 2,
        node_version: "v".into(),
        dsh_version: "d".into(),
    };
    assert_eq!(
        keys_of(&exported),
        sorted(&["path", "bytes", "entries", "node_version", "dsh_version"]),
    );

    // 安装失败（`ai_runtime_install` 的错误体）：四段分开，界面才能"先说卡在哪、再贴原话"
    let failure = RuntimeFailure::busy();
    assert_eq!(keys_of(&failure), sorted(&["step_index", "step", "summary", "raw"]));
    // `busy` 与具体步骤无关 → step_index 必须是 null（界面据此不高亮任何一格）
    assert_eq!(
        serde_json::to_value(&failure).unwrap().get("step_index"),
        Some(&serde_json::Value::Null),
        "与步骤无关的失败不能假装卡在某一步"
    );

    // 应用自己的数据/日志目录（设置 > 通用 > 数据与日志）：三个路径原样显示给用户，
    // 用户照着它去翻日志——字段名错了就是界面上那行路径空白
    let paths = AppPaths {
        data_dir: "d".into(),
        log_dir: "d/logs".into(),
        log_file: "d/logs/nexus.log".into(),
    };
    assert_eq!(keys_of(&paths), sorted(&["data_dir", "log_dir", "log_file"]));

    // jar 条目（JarViewer）
    let entry = JarEntryInfo {
        name: "a.txt".into(),
        is_dir: false,
        size: 1,
        compressed_size: 1,
    };
    assert_eq!(keys_of(&entry), sorted(&["name", "is_dir", "size", "compressed_size"]));

    // 日志行（LogViewer / logStore 按 seq 幂等合并）
    let line = LogLine {
        seq: 1,
        timestamp: "t".into(),
        stream: "stdout".into(),
        text: "x".into(),
    };
    assert_eq!(keys_of(&line), sorted(&["seq", "timestamp", "stream", "text"]));

    // 日志批量事件载荷
    let batch = ServiceLogBatchPayload {
        service_key: "k".into(),
        lines: vec![],
    };
    assert_eq!(keys_of(&batch), sorted(&["service_key", "lines"]));

    // 文件变更事件（watcher 推送 + store 消费）
    let change = FileChange {
        path: "p".into(),
        service_name: "n".into(),
        service_id: "s".into(),
        kind: "modify".into(),
        restart_mode: 0,
    };
    assert_eq!(
        keys_of(&change),
        sorted(&["path", "service_name", "service_id", "kind", "restart_mode"])
    );
    let event = FileChangeEvent {
        project_id: "p".into(),
        project_name: "n".into(),
        changes: vec![],
    };
    assert_eq!(keys_of(&event), sorted(&["project_id", "project_name", "changes"]));
    // 文件树监听事件（set_tree_watch_dirs → tree-dir-changed）
    let tree_event = crate::core::tree_watcher::TreeDirsChanged { dirs: vec![], resync: false };
    assert_eq!(keys_of(&tree_event), sorted(&["dirs", "resync"]));

    // 文本搜索
    let item = SearchResultItem {
        path: "p".into(),
        name: "n".into(),
        line: 1,
        snippet: "s".into(),
    };
    assert_eq!(keys_of(&item), sorted(&["path", "name", "line", "snippet"]));
    let resp = SearchResponse { results: vec![], truncated: false, skipped: None };
    // skipped 带 skip_serializing_if：没有原因时它**不出现**在载荷里（前端按可选字段读）
    assert_eq!(keys_of(&resp), sorted(&["results", "truncated"]));
    let resp_skipped = SearchResponse { results: vec![], truncated: false, skipped: Some("x".into()) };
    assert_eq!(keys_of(&resp_skipped), sorted(&["results", "truncated", "skipped"]));

    // 模板导入结果（响应 DTO：snake_case；前端的 ImportTemplatesResult 原样对应）
    // Node 运行时（左上角「Node 版本」面板）
    let node_rt = NodeRuntimeStatus {
        available: true, root: String::new(), installed: vec![], current: String::new(), reason: String::new(),
    };
    assert_eq!(keys_of(&node_rt), sorted(&["available", "root", "installed", "current", "reason"]));
    // 可安装版本索引（面板上的搜索框筛的就是它；前端 NodeVersionIndex 原样对应）
    let info = NodeVersionInfo { version: String::new(), lts: String::new() };
    assert_eq!(keys_of(&info), sorted(&["version", "lts"]));
    let index = NodeVersionIndex { versions: vec![], index_url: String::new() };
    assert_eq!(keys_of(&index), sorted(&["versions", "index_url"]));
    let nvm_res = NvmCommandResult { ok: true, output: String::new() };
    assert_eq!(keys_of(&nvm_res), sorted(&["ok", "output"]));
    let nvm_inst = NvmInstallResult { ok: true, code: Some(0), path: String::new() };
    assert_eq!(keys_of(&nvm_inst), sorted(&["ok", "code", "path"]));

    let imp = ImportTemplatesResult {
        imported: 0, duplicated: 0, missing_tools: vec![], missing_dirs: vec![],
    };
    assert_eq!(keys_of(&imp), sorted(&["imported", "duplicated", "missing_tools", "missing_dirs"]));

    // 编辑器读文件（保存时原样回传 modified 做"外部已改"检测）与 hex 分页
    let read = ReadFileResponse {
        content: String::new(),
        is_binary: false,
        size: 0,
        line_ending: "lf".into(),
        encoding: "utf8".into(),
        modified: None,
    };
    assert_eq!(
        keys_of(&read),
        sorted(&["content", "is_binary", "size", "line_ending", "encoding", "modified"])
    );
    let hex = HexPage { offset: 0, bytes: vec![], total_size: 0 };
    assert_eq!(keys_of(&hex), sorted(&["offset", "bytes", "total_size"]));

    // 粘贴结果（created/failed 决定界面提示哪一半成功；skipped 是"复制成功但内容不全"
    // 的那一类——被跳过的符号链接/联接点，界面必须单独说，不能并进任一边；
    // replaced 是覆盖时被移入回收站的原项，skipped_by_user 是用户在同名弹框里选「跳过」的）
    let paste = PasteFilesResult {
        created: vec![], failed: vec![], skipped: vec![], replaced: vec![], skipped_by_user: vec![],
    };
    assert_eq!(
        keys_of(&paste),
        sorted(&["created", "failed", "skipped", "replaced", "skipped_by_user"])
    );

    // 粘贴的两阶段响应：`status` 是判别式，前端靠它分流"弹框"还是"报结果"。
    // 改名（或丢掉 tag）不会编译报错，只会让界面把两种结局混成一种
    let done = PasteResponse::Done(paste);
    assert_eq!(
        keys_of(&done),
        sorted(&["status", "created", "failed", "skipped", "replaced", "skipped_by_user"])
    );
    let conflict = PasteResponse::Conflict {
        conflicts: vec![PasteConflict { name: "a.txt".into(), existing_is_dir: false }],
        sources: vec![],
    };
    assert_eq!(keys_of(&conflict), sorted(&["status", "conflicts", "sources"]));

    // 同名冲突项（弹框据此列出"目标里已有哪些同名项目"并说明替换代价）
    let pc = PasteConflict { name: "a.txt".into(), existing_is_dir: true };
    assert_eq!(keys_of(&pc), sorted(&["name", "existing_is_dir"]));

    // 服务行（前端 Service 类型 14 个字段一一对应）
    let svc = Service {
        id: "s".into(),
        project_id: "p".into(),
        name: "n".into(),
        command: "c".into(),
        cwd: "d".into(),
        watch_paths: "[]".into(),
        watch_include: "*".into(),
        watch_exclude: "".into(),
        env_vars: "".into(),
        restart_mode: 0,
        enabled: true,
        show_file_tree: false,
        open_enabled: false,
        open_port: 0,
        sort_index: 0,
        tool_commands: "[]".into(),
        build_command: String::new(),
        build_timeout_secs: crate::models::DEFAULT_BUILD_TIMEOUT_SECS,
        boot_enabled: false,
        boot_order: 0,
        boot_check: String::new(),
        boot_required: false,
        boot_credential_mode: "s4u".into(),
        health_check: String::new(),
        health_required: true,
        crash_restart: true,
    };
    assert_eq!(
        keys_of(&svc),
        sorted(&[
            "id", "project_id", "name", "command", "cwd", "watch_paths", "watch_include",
            "watch_exclude", "env_vars", "restart_mode", "enabled", "show_file_tree",
            "open_enabled", "open_port", "sort_index", "tool_commands", "build_command",
            "build_timeout_secs", "boot_enabled", "boot_order", "boot_check", "boot_required",
            "boot_credential_mode", "health_check", "health_required", "crash_restart",
        ])
    );

    // ── ARCH-11：以下是原先未覆盖的 13 个 DTO，补全后"改名静默失效"才没有盲区 ──

    // 文件树条目（FileTree 靠 is_dir 决定能否展开——改名会让**所有目录变成文件**）
    let fe = FileEntry {
        name: "a".into(),
        path: "p".into(),
        is_dir: true,
        size: 0,
        extension: None,
    };
    assert_eq!(keys_of(&fe), sorted(&["name", "path", "is_dir", "size", "extension"]));

    // jar 条目内容（编辑器按 kind 分流文本/反编译/二进制）
    let jc = JarEntryContent { content: String::new(), kind: "binary".into(), size: 0 };
    assert_eq!(keys_of(&jc), sorted(&["content", "kind", "size"]));

    // 项目与项目详情
    let proj = Project {
        id: "p".into(),
        name: "n".into(),
        path: "d".into(),
        pinned: false,
        sort_index: 0,
    };
    assert_eq!(keys_of(&proj), sorted(&["id", "name", "path", "pinned", "sort_index"]));
    let detail = ProjectDetail { project: proj, services: vec![] };
    assert_eq!(keys_of(&detail), sorted(&["project", "services"]));

    // 拖入文件夹/快捷方式参数后的消费结果：前端按 created 区分「已创建」还是「已定位」
    let opened = OpenedProject {
        project: Project {
            id: "p2".into(),
            name: "n2".into(),
            path: "D:/p2".into(),
            pinned: false,
            sort_index: 0,
        },
        created: true,
    };
    assert_eq!(keys_of(&opened), sorted(&["project", "created"]));
    let open_result = OpenProjectsResult { projects: vec![opened], errors: vec![] };
    assert_eq!(keys_of(&open_result), sorted(&["projects", "errors"]));

    // 工具命令与打开工具/绑定/服务模板
    //
    // `ToolCommand` 尤其要钉死：它**序列化后写进 services.tool_commands 的 TEXT 列**
    // （见 service.rs 的写入校验）——改名不只是界面读不到，而是历史行里的超时配置
    // 静默回落到默认 60 秒。
    let tc = ToolCommand { id: "t".into(), name: "n".into(), command: "c".into(), timeout_secs: None };
    assert_eq!(keys_of(&tc), sorted(&["id", "name", "command", "timeout_secs"]));
    let ot = OpenTool {
        id: "o".into(),
        name: "n".into(),
        command: "c".into(),
        executable: "e".into(),
        args: "a".into(),
    };
    assert_eq!(keys_of(&ot), sorted(&["id", "name", "command", "executable", "args"]));
    let bind = ServiceOpenToolBinding { service_id: "s".into(), tool_id: "t".into() };
    assert_eq!(keys_of(&bind), sorted(&["service_id", "tool_id"]));
    let tpl = ServiceTemplate {
        id: "t".into(),
        name: "n".into(),
        command: "c".into(),
        cwd: "d".into(),
        watch_paths: "[]".into(),
        watch_include: "*".into(),
        watch_exclude: "".into(),
        env_vars: "".into(),
        restart_mode: 0,
        enabled: true,
        show_file_tree: false,
        open_enabled: false,
        open_port: 0,
        tool_commands: "[]".into(),
        build_command: String::new(),
        build_timeout_secs: crate::models::DEFAULT_BUILD_TIMEOUT_SECS,
        open_tool_id: "".into(),
        crash_restart: true,
        created_at: "t".into(),
    };
    assert_eq!(
        keys_of(&tpl),
        sorted(&[
            "id", "name", "command", "cwd", "watch_paths", "watch_include", "watch_exclude",
            "env_vars", "restart_mode", "enabled", "show_file_tree", "open_enabled",
            "open_port", "tool_commands", "build_command", "build_timeout_secs", "open_tool_id",
            "crash_restart", "created_at",
        ])
    );

    // 删除工具前的引用清单（UX-4：删除入口是个 11px 图标，而它会级联解除所有服务的绑定）
    let detected = DetectedToolsResult { added: vec![], skipped: 0 };
    assert_eq!(keys_of(&detected), sorted(&["added", "skipped"]));
    let usage = OpenToolUsage { services: vec![], templates: vec![] };
    assert_eq!(keys_of(&usage), sorted(&["services", "templates"]));

    // 更新服务的结果：保存本身成功，附带的"文件监听是否热刷新成功"（CQ-35 —— 保存成功
    // 而监听没生效时界面必须能说出来，所以它不能是一个只表示成败的 `void`）
    let upd = UpdateServiceResult {
        watch_refreshed: true, watch_error: String::new(), boot_manifest_error: String::new(),
    };
    assert_eq!(
        keys_of(&upd),
        sorted(&["watch_refreshed", "watch_error", "boot_manifest_error"])
    );

    // 服务启停统一工作流（ARCH-7②）的结果：前端 processApi 与 MCP 共用同一形状
    let start_out = crate::commands::service_workflow::StartServiceOutcome {
        started: true, port_conflict: None, watch_error: None, other_enabled_not_running: vec![],
    };
    assert_eq!(keys_of(&start_out), sorted(&[
        "started", "port_conflict", "watch_error", "other_enabled_not_running",
    ]));
    let start_proj_out = crate::commands::service_workflow::StartProjectOutcome {
        errors: vec![], cancelled: false, watch_error: None,
    };
    assert_eq!(keys_of(&start_proj_out), sorted(&["errors", "cancelled", "watch_error"]));

    // 结构化错误：{code, message}（前端按 code 分支、message 展示；旧式字符串错误仍是字符串）
    let app_err = crate::error::AppError::new("project_not_found", "项目不存在");
    assert_eq!(keys_of(&app_err), sorted(&["code", "message"]));

    // 运行状态总览（前端按 exit_code 去重 + 失败态渲染；followed_log 供右键菜单
    // 显示「取消跟随日志（文件名）」）
    let run = RunningService {
        service_id: "s".into(), project_id: "p".into(), followed_log: None, source: "local".into(),
        phase: "ready".into(), health_note: None, listening_ports: vec![8080],
    };
    assert_eq!(keys_of(&run), sorted(&[
        "service_id", "project_id", "followed_log", "source", "phase", "health_note", "listening_ports",
    ]));
    let failed = FailedService {
        service_id: "s".into(), service_name: "svc".into(), exit_code: Some(1),
        timestamp: "t".into(), source: "local".into(),
        port_conflict: None, uptime_ms: None, crash_restart: true,
    };
    assert_eq!(keys_of(&failed), sorted(&[
        "service_id", "service_name", "exit_code", "timestamp", "source", "crash_restart",
    ]));
    // 运行时长只在能算出来时出现（崩溃自动重启据此区分启动失败），None 时省略
    let failed_with_uptime = FailedService {
        service_id: "s".into(), service_name: "svc".into(), exit_code: Some(1),
        timestamp: "t".into(), source: "local".into(),
        port_conflict: None, uptime_ms: Some(30_000), crash_restart: true,
    };
    assert_eq!(keys_of(&failed_with_uptime), sorted(&[
        "service_id", "service_name", "exit_code", "timestamp", "source",
        "uptime_ms", "crash_restart",
    ]));

    // 端口冲突：失败卡片与启动前预检共用（前端按 port/occupants 渲染处置入口）
    let conflict = PortConflict {
        port: 8080,
        occupants: vec![PortOccupant {
            pid: 1234, name: "java.exe".into(), path: Some("C:/Java/bin/java.exe".into()), is_self: false,
        }],
    };
    assert_eq!(keys_of(&conflict), sorted(&["port", "occupants"]));
    assert_eq!(keys_of(&conflict.occupants[0]), sorted(&["pid", "name", "path", "is_self"]));
    // Some 时 FailedService 必须带上该字段（None 时省略，旧字段契约不变）
    let failed_with_conflict = FailedService {
        service_id: "s".into(), service_name: "svc".into(), exit_code: Some(1),
        timestamp: "t".into(), source: "local".into(),
        port_conflict: Some(conflict), uptime_ms: None, crash_restart: true,
    };
    assert_eq!(keys_of(&failed_with_conflict), sorted(&[
        "service_id", "service_name", "exit_code", "timestamp", "source",
        "port_conflict", "crash_restart",
    ]));
    // 崩溃自动重启通知（事件 service-auto-restart）：前端按 status 决定提示文案
    let notice = crate::commands::process::AutoRestartNotice {
        service_id: "s".into(), service_name: "n".into(), status: "gave_up",
        attempts: 5, error: "e".into(),
    };
    assert_eq!(keys_of(&notice), sorted(&[
        "service_id", "service_name", "status", "attempts", "error",
    ]));
    // 自制通知小窗的载荷：前端 NoticeWindow 按这些字段渲染
    let notice_payload = crate::commands::notify::NoticePayload {
        title: "t".into(), body: "b".into(), level: "error".into(),
    };
    assert_eq!(keys_of(&notice_payload), sorted(&["title", "body", "level"]));
    let ps = ProcessStatus { running: vec![], failed: vec![] };
    assert_eq!(keys_of(&ps), sorted(&["running", "failed"]));
    // 删除结果：删除成功但停止进程失败时必须能把原因带回前端
    let del = DeleteResult { stop_warnings: vec![] };
    assert_eq!(keys_of(&del), sorted(&["stop_warnings"]));
    // 「全部启动」结果：cancelled 决定调用方是否还要开项目级文件监听
    let spr = crate::commands::process::StartProjectResult { errors: vec![], cancelled: false };
    assert_eq!(keys_of(&spr), sorted(&["errors", "cancelled"]));

    // 开机启动器状态（设置 > 服务开机启动）
    let boot = BootRunnerStatus {
        mode: "s4u".into(),
        installed: false,
        task_name: "n".into(),
        task_logon_type: String::new(),
        task_path_ok: false,
        runner_path: "p".into(),
        runner_installed: false,
        runner_reachable: false,
        runner_alive: false,
        running_mode: String::new(),
        runner_pid: None,
        heartbeat_at: String::new(),
        boot_service_count: 0,
        state: "not_installed".into(),
        message: String::new(),
    };
    assert_eq!(
        keys_of(&boot),
        sorted(&[
            "mode", "installed", "task_name", "task_logon_type", "task_path_ok",
            "runner_path", "runner_installed",
            "runner_reachable", "runner_alive", "running_mode", "runner_pid", "heartbeat_at",
            "boot_service_count", "state", "message",
        ])
    );
    let toggle = BootToggleResult { boot_enabled: true, boot_manifest_error: String::new() };
    assert_eq!(keys_of(&toggle), sorted(&["boot_enabled", "boot_manifest_error"]));
    let boot_svc = BootServiceStatus {
        service_id: "s".into(),
        name: "n".into(),
        project_id: "p".into(),
        mode: "s4u".into(),
        phase: "ready".into(),
        alive: true,
        pid: Some(1),
        started_at: String::new(),
        ready_at: String::new(),
        exit_code: None,
        error: String::new(),
        log_path: String::new(),
        runner_reachable: true,
        runner_alive: true,
        configured: true,
        service_exists: true,
        project_exists: true,
    };
    assert_eq!(
        keys_of(&boot_svc),
        sorted(&[
            "service_id", "name", "project_id", "mode", "phase", "alive", "pid",
            "started_at", "ready_at", "exit_code", "error", "log_path",
            "runner_reachable", "runner_alive", "configured",
            "service_exists", "project_exists",
        ])
    );

    // 工具命令结果与实时输出（PERF-11 起输出改成批量事件）
    let tcr = ToolCommandResult { success: true, output: String::new(), exit_code: Some(0) };
    assert_eq!(keys_of(&tcr), sorted(&["success", "output", "exit_code"]));
    let line = ToolCommandLogLine { stream: "stdout".into(), data: "x".into() };
    assert_eq!(keys_of(&line), sorted(&["stream", "data"]));
    let tcb = ToolCommandLogBatchPayload { run_id: "r".into(), lines: vec![] };
    assert_eq!(keys_of(&tcb), sorted(&["run_id", "lines"]));
}

#[test]
fn test_request_params_are_camel_case() {
    // 请求参数走 Tauri 的驼峰约定：前端传 projectId / watchPaths / toolCommands …
    let json = serde_json::json!({
        "projectId": "p1",
        "name": "svc",
        "command": "npm run dev",
        "cwd": "C:/p",
        "watchPaths": "[]",
        "envVars": "",
        "restartMode": 0,
        "toolCommands": "[]",
        // 这五个都是 #[serde(default)]：键名写错会静默回落到默认值（开机配置丢失）
        "bootEnabled": true,
        "bootOrder": 7,
        "bootCheck": "{\"type\":\"tcp\",\"host\":\"127.0.0.1\",\"port\":8080}",
        "bootRequired": true,
        "bootCredentialMode": "password",
        "crashRestart": false,
        // 2026-12-15 审计：以下字段全是 #[serde(default)]，旧测试没断言 → 键名写错会静默取默认值
        "buildCommand": "npm run build",
        "buildTimeoutSecs": 777,
        "watchInclude": "*.ts",
        "watchExclude": "dist",
        "enabled": false,
        "showFileTree": true,
        "openEnabled": true,
        "openPort": 4321,
        "healthCheck": "{\"type\":\"tcp\",\"host\":\"127.0.0.1\",\"port\":1234}",
        "healthRequired": false,
    });
    let params: AddServiceParams = serde_json::from_value(json).expect("应能按驼峰反序列化");
    assert_eq!(params.project_id, "p1");
    assert_eq!(params.restart_mode, 0);
    assert_eq!(params.tool_commands, "[]");
    assert_eq!(params.boot_enabled, Some(true), "bootEnabled 被静默忽略");
    assert_eq!(params.boot_order, Some(7), "bootOrder 被静默忽略");
    assert!(params.boot_check.as_deref().unwrap_or("").contains("8080"), "bootCheck 被静默忽略");
    assert_eq!(params.boot_required, Some(true), "bootRequired 被静默忽略");
    assert_eq!(params.boot_credential_mode.as_deref(), Some("password"), "bootCredentialMode 被静默忽略");
    assert_eq!(params.crash_restart, Some(false), "crashRestart 被静默忽略");
    assert_eq!(params.build_command.as_deref(), Some("npm run build"), "buildCommand 被静默忽略");
    assert_eq!(params.build_timeout_secs, Some(777), "buildTimeoutSecs 被静默忽略");
    assert_eq!(params.watch_include.as_deref(), Some("*.ts"), "watchInclude 被静默忽略");
    assert_eq!(params.watch_exclude.as_deref(), Some("dist"), "watchExclude 被静默忽略");
    assert_eq!(params.enabled, Some(false), "enabled 被静默忽略");
    assert_eq!(params.show_file_tree, Some(true), "showFileTree 被静默忽略");
    assert_eq!(params.open_enabled, Some(true), "openEnabled 被静默忽略");
    assert_eq!(params.open_port, Some(4321), "openPort 被静默忽略");
    assert!(params.health_check.as_deref().unwrap_or("").contains("1234"), "healthCheck 被静默忽略");
    assert_eq!(params.health_required, Some(false), "healthRequired 被静默忽略");

    // ARCH-12：`SearchParams` 的这三个字段都带 `#[serde(default)]`——这里丢了
    // `rename_all = "camelCase"` 不会报 `missing field`，而是**静默取默认值**：
    // 用户勾了"区分大小写"、把上限调到 5000，全部被无声忽略。
    // 所以断言必须"读到了与默认值不同的值"（true vs 默认 false、5000 vs 默认 1000），
    // 只断言字段存在是不够的——那正是回落路径也会满足的条件。
    let json = serde_json::json!({
        "root": "C:/p",
        "query": "needle",
        "extensions": ["ts", "tsx"],
        "caseSensitive": true,
        "maxResults": 5000,
    });
    let sp: SearchParams = serde_json::from_value(json).expect("应能按驼峰反序列化");
    assert_eq!(sp.root, "C:/p");
    assert_eq!(sp.query, "needle");
    assert_eq!(sp.extensions, vec!["ts".to_string(), "tsx".to_string()], "extensions 被静默忽略");
    assert_eq!(sp.max_results, 5000, "maxResults 被静默回落到默认 1000");
    assert!(sp.case_sensitive, "caseSensitive 被静默回落到默认 false");

    // ARCH-21：请求侧此前**一个字段断言都没有**（守卫的判据看不见只 derive Deserialize 的
    // 结构体）。这四个是服务/模板/工具三类编辑弹窗提交的载荷——字段名写错等于"某个设置
    // 改了不生效"：`rename_all` 丢了会直接报缺字段（响亮），但**字段名与前端对不上**时
    // 前端传的值会被静默忽略，界面照说"已保存"。
    let upd: UpdateServiceParams = serde_json::from_value(serde_json::json!({
        "id": "s1", "name": "svc", "command": "npm run dev", "cwd": "C:/p",
        "watchPaths": "[\"C:/p\"]", "watchInclude": "*.ts", "watchExclude": "dist",
        "envVars": "K=V", "restartMode": 2, "enabled": false, "showFileTree": true,
        "toolCommands": "[{\"id\":\"c1\"}]",
        "bootEnabled": true, "bootOrder": 9,
        "bootCheck": "{\"type\":\"tcp\",\"host\":\"127.0.0.1\",\"port\":8080}",
        "bootRequired": true, "bootCredentialMode": "s4u", "crashRestart": false,
        "openEnabled": true, "openPort": 4321,
        "buildCommand": "npm run build", "buildTimeoutSecs": 777,
        "healthCheck": "{\"type\":\"tcp\",\"host\":\"127.0.0.1\",\"port\":1234}",
        "healthRequired": false,
    })).expect("UpdateServiceParams 应能按驼峰反序列化");
    assert_eq!(upd.id, "s1");
    assert_eq!(upd.watch_paths, "[\"C:/p\"]", "watchPaths 被静默忽略");
    assert_eq!(upd.watch_include, "*.ts", "watchInclude 被静默忽略");
    assert_eq!(upd.restart_mode, 2, "restartMode 被静默忽略");
    assert!(!upd.enabled && upd.show_file_tree, "两个展示开关被静默忽略");
    assert_eq!(upd.tool_commands, "[{\"id\":\"c1\"}]", "toolCommands 被静默忽略");
    assert!(upd.boot_enabled && upd.boot_required, "开机开关被静默忽略");
    assert_eq!(upd.boot_order, 9, "bootOrder 被静默忽略");
    assert_eq!(upd.crash_restart, Some(false), "crashRestart 被静默忽略");
    assert!(upd.boot_check.contains("8080"), "bootCheck 被静默忽略");
    assert_eq!(upd.boot_credential_mode, "s4u", "bootCredentialMode 被静默忽略");
    assert!(upd.open_enabled, "openEnabled 被静默忽略");
    assert_eq!(upd.open_port, 4321, "openPort 被静默忽略");
    assert_eq!(upd.build_command.as_deref(), Some("npm run build"), "buildCommand 被静默忽略");
    assert_eq!(upd.build_timeout_secs, Some(777), "buildTimeoutSecs 被静默忽略");
    assert!(upd.health_check.as_deref().unwrap_or("").contains("1234"), "healthCheck 被静默忽略");
    assert_eq!(upd.health_required, Some(false), "healthRequired 被静默忽略");

    let tpl: UpdateServiceTemplateParams = serde_json::from_value(serde_json::json!({
        "id": "t1", "name": "tpl", "command": "c", "cwd": "C:/p",
        "watchPaths": "[]", "watchInclude": "*", "watchExclude": "", "envVars": "",
        "restartMode": 1, "enabled": true, "showFileTree": false,
        "toolCommands": "[]", "openToolId": "tool1", "crashRestart": false,
        "openEnabled": true, "openPort": 4321,
        "buildCommand": "npm run build", "buildTimeoutSecs": 777,
    })).expect("UpdateServiceTemplateParams 应能按驼峰反序列化");
    assert_eq!(tpl.open_tool_id, "tool1", "openToolId 被静默忽略（模板的默认打开工具会丢）");
    assert_eq!(tpl.crash_restart, Some(false), "crashRestart 被静默忽略");
    assert!(tpl.open_enabled, "openEnabled 被静默忽略");
    assert_eq!(tpl.open_port, 4321, "openPort 被静默忽略");
    assert_eq!(tpl.build_command.as_deref(), Some("npm run build"), "buildCommand 被静默忽略");
    assert_eq!(tpl.build_timeout_secs, Some(777), "buildTimeoutSecs 被静默忽略");

    let created: CreateServiceTemplateParams = serde_json::from_value(serde_json::json!({
        "name": "tpl", "command": "c", "cwd": "C:/p",
        "watchPaths": "[]", "watchInclude": "*", "watchExclude": "", "envVars": "",
        "restartMode": 1, "enabled": true, "showFileTree": false,
        "toolCommands": "[]", "openToolId": "", "crashRestart": false,
        "openEnabled": true, "openPort": 4321,
        "buildCommand": "npm run build", "buildTimeoutSecs": 777,
    })).expect("CreateServiceTemplateParams 应能按驼峰反序列化");
    assert_eq!(created.name, "tpl");
    assert_eq!(created.restart_mode, 1, "restartMode 被静默忽略");
    assert_eq!(created.crash_restart, Some(false), "crashRestart 被静默忽略");
    assert!(created.open_enabled, "openEnabled 被静默忽略");
    assert_eq!(created.open_port, 4321, "openPort 被静默忽略");
    assert_eq!(created.build_command.as_deref(), Some("npm run build"), "buildCommand 被静默忽略");
    assert_eq!(created.build_timeout_secs, Some(777), "buildTimeoutSecs 被静默忽略");

    // 工具：`id` 为 null 是"新建"语义（见 `save_open_tool`），必须能显式收到 null
    let tool: SaveOpenToolParams = serde_json::from_value(serde_json::json!({
        "id": null, "name": "IDEA", "executable": "C:/idea64.exe", "args": "{path}",
    })).expect("SaveOpenToolParams 应能按驼峰反序列化");
    assert!(tool.id.is_none(), "id: null 应读成「新建」");
    assert_eq!(tool.name, "IDEA", "name 被静默忽略");
    assert_eq!(tool.executable, "C:/idea64.exe", "executable 被静默忽略");
    assert_eq!(tool.args, "{path}", "args 被静默忽略");

    // 反面：若真按 snake_case 传，则必然**读不到**（证明上面的断言确实在测驼峰映射）
    let snake = serde_json::json!({
        "root": "C:/p",
        "query": "needle",
        "case_sensitive": true,
        "max_results": 5000,
    });
    let sp2: SearchParams = serde_json::from_value(snake).expect("root/query 命中即可反序列化");
    assert_eq!(sp2.max_results, 1000, "snake_case 不该被读到（读到说明 rename_all 失效）");
    assert!(!sp2.case_sensitive, "snake_case 不该被读到");
}

/// 同名冲突策略的**线上取值**：前端弹框三选一回传的就是这三个字符串。
///
/// 只测反序列化——**这才是运行时真正走的方向**（后端从不把策略发回前端）。
/// 这条路上没有类型检查帮忙：前端写的是字符串常量（见 `utils/pasteResult.ts` 的
/// `ConflictPolicy`），改一边不会编译报错，只会在用户点下按钮时抛一句 `unknown variant`，
/// 且**三个选项一起坏**：粘贴从此完全不可用。
#[test]
fn test_conflict_policy_wire_values() {
    use serde_json::json;
    assert_eq!(serde_json::from_value::<ConflictPolicy>(json!("rename")).unwrap(), ConflictPolicy::Rename);
    assert_eq!(serde_json::from_value::<ConflictPolicy>(json!("overwrite")).unwrap(), ConflictPolicy::Overwrite);
    assert_eq!(serde_json::from_value::<ConflictPolicy>(json!("skip")).unwrap(), ConflictPolicy::Skip);
    // 反面：取值拼错/改名必须**报错**，不能静默落回某个默认策略——
    // 落回 rename 还算轻（多一个 " (2)"），落回 overwrite 就是用户没选也覆盖
    assert!(
        serde_json::from_value::<ConflictPolicy>(json!("replace")).is_err(),
        "未知取值必须报错，而不是落回默认策略"
    );
}

/// 从 `struct X` / `pub struct X` / `pub(crate) struct X` 这类行里取出类型名。
/// 严格要求行首就是声明（剥掉可见性修饰后必须直接是 `struct `），
/// 这样注释、`impl X {`、`let x = Foo { … }` 都不会被误判。
fn struct_name(line: &str) -> Option<&str> {
    let mut rest = line;
    for kw in ["pub(crate) ", "pub(super) ", "pub "] {
        if let Some(r) = rest.strip_prefix(kw) {
            rest = r;
            break;
        }
    }
    let rest = rest.strip_prefix("struct ")?;
    let name = rest.split(|c: char| !c.is_alphanumeric() && c != '_').next()?;
    (!name.is_empty()).then_some(name)
}

/// derive 列表里有没有这一项。**按项比对而不是子串包含**：
/// `"Deserialize".contains("Serialize")` 是 false（大小写不同），而反向的子串匹配又会把
/// `serde::Serialize` 这类限定路径漏掉——两个方向都错，所以取 `::` 后的最后一段逐项比。
fn derives(list: &str, name: &str) -> bool {
    list.split(',')
        .any(|d| d.trim().rsplit("::").next() == Some(name))
}

/// 扫描结果：两个方向分开列。
///
/// 为什么要分（ARCH-21）：原扫描只认 `Serialize`，而请求 DTO 只 derive `Deserialize`——
/// 于是"新增一个请求 DTO"从来不会让守卫变红（判据见 `scan_ipc_structs` 内的说明）。
struct IpcStructs {
    /// 出前端的载荷（响应 DTO / 事件 payload）：字段名一律 snake_case
    serialize: Vec<String>,
    /// 前端传进来的参数（请求 DTO）：字段名一律 camelCase
    deserialize: Vec<String>,
}

/// 扫 `src/` 下「`#[derive(…Serialize…)` / `#[derive(…Deserialize…)` 紧跟的结构体」的名字
/// （跳过测试代码段）。启发式，且**故意宽松**：漏报（例如 derive 跨多行）只是退回今天的行为，
/// 不会造成损害；误报的代价是在豁免清单里加一行。它的目的是提醒，不是证明。
fn scan_ipc_structs() -> IpcStructs {
    fn walk(dir: &std::path::Path, out: &mut IpcStructs) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
                continue;
            }
            if p.extension().and_then(|s| s.to_str()) != Some("rs") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            // **按 derive 里的类型名判断**（ARCH-21）：原判据是
            // `t.contains("Serialize")`，而 `"#[derive(Deserialize)]".contains("Serialize")`
            // 恰好是 **false**（Deserialize 里的 s 是小写）——于是所有只 derive Deserialize 的
            // **请求 DTO** 对这条守卫完全不可见，守卫给出了虚假保证："仓库里多了一个 DTO"
            // 会变成一次显式决定，实际只管得住响应侧。这里分开记两个方向。
            let (mut saw_serialize, mut saw_deserialize) = (false, false);
            // 测试段之后的类型不是 IPC 载荷（守卫只关心生产代码）。
            // **只在 `#[cfg(test)]` 紧跟 `mod …` 时停止**：文件中部还有 `#[cfg(test)]`
            // 的测试辅助函数（core/process.rs、core/ai.rs），按“见到 cfg(test) 就停”
            // 会让扫描器从那里开始失明，后面新增的 DTO 静默不被守卫看见。
            let mut pending_cfg_test = false;
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with("#[cfg(test)]") {
                    pending_cfg_test = true;
                    continue;
                }
                if pending_cfg_test {
                    if t.starts_with("mod ") {
                        break; // 测试模块之后才是真正的非生产代码
                    }
                    pending_cfg_test = false;
                }
                if t.starts_with("#[") {
                    if let Some(rest) = t.split("derive(").nth(1) {
                        let list = rest.split(")").next().unwrap_or("");
                        saw_serialize = derives(list, "Serialize");
                        saw_deserialize = derives(list, "Deserialize");
                    }
                    continue; // 其余属性（#[serde(…)] 等）不影响判定
                }
                if let Some(name) = struct_name(t) {
                    if saw_serialize {
                        out.serialize.push(name.to_string());
                    }
                    if saw_deserialize {
                        out.deserialize.push(name.to_string());
                    }
                }
                saw_serialize = false;
                saw_deserialize = false;
            }
        }
    }
    let mut out = IpcStructs { serialize: Vec::new(), deserialize: Vec::new() };
    walk(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")), &mut out);
    out
}

/// ARCH-11③：DTO 覆盖清单守卫。
///
/// 为什么需要它（而不是靠人记得）：`contract.rs` 的价值是"字段改名 → 测试红"，
/// 但它只能守住**已经在清单里**的类型——新增一个响应 DTO 却忘了补断言时，
/// 编译干净、测试全绿，前端拿到的 `undefined` 要到运行时才暴露，而这正是
/// ARCH-11 描述的失败模式本身。这条测试把"仓库里多了一个 Serialize 结构体"
/// 变成一次**显式的决定**：要么补断言，要么在这里写明它为什么不是 IPC 载荷。
///
/// 响应侧覆盖清单（与 `test_response_dtos_are_snake_case` 的断言一一对应）。
///
/// 提到模块级是为了让**请求侧**那条守卫也能看见它（ARCH-21）：同一批结构体（`Service`/
/// `Project`/…）两个方向都 derive，请求侧清单里不必重列一遍。
const COVERED_RESPONSE: &[&str] = &[
        // AiRunningSession = 「切换 AI 会话」列表项（ai_sessions 返回值，只带 cwd）
        "AiStatus", "AiMcpStatus", "AiRunningSession", "DshVersionInfo", "AppPaths",
        // 文件夹拖入/快捷方式参数 → 创建或定位项目（`take_pending_projects` 返回值）
        "OpenedProject", "OpenProjectsResult",
        "ServiceDraftPayload", "NexusDataChanged", "ConfirmRequest",
        // 结构化错误（{code,message}）：Tauri reject 载荷，前端 toMessage 读 message、
        // errorCode 读 code 做分支（project_not_found / build_cancelled / file_conflict）
        "AppError",
        // AI 私有运行时：状态走 invoke，进度走 `ai-runtime-progress` 事件，失败体是
        // `ai_runtime_install` 的 Err 载荷——三条都出前端，字段名都得钉住
        "DshProbe", "AiRuntimeStatus", "RuntimeProgress", "RuntimeFailure",
        // 导出 / 导入：进度走 `ai-runtime-transfer-progress` 事件，导出结果走 invoke 返回值
        "RuntimeTransferProgress", "RuntimeExportResult",
        // 豁免：`RuntimeManifest` 是**压缩包里的文件格式**（manifest.json），只在
        // core::runtime 内部读写，不经 IPC。它同时 derive 了 Deserialize，请求侧守卫也看得见
        "RuntimeManifest",
        // 豁免：`AiRuntime` 是**进程内的句柄**（一对绝对路径 + 版本号），只给 `spawn_dsh_web`
        // 用，从不经 IPC 出前端——前端看到的是 `AiRuntimeStatus`（它才是那个载荷的 DTO）。
        // 保留 `Serialize` 只为一件事：安装成功时记一条含它的日志（`log::info!` 的 `{}` 需要）
        "AiRuntime",
        // 豁免：`ManualConfig` 是**磁盘上的配置文件格式**（`<data_dir>/ai-runtime.json`），
        // 只在 core::runtime 内部读写，不过 IPC。它同时 derive 了 Deserialize，
        // 所以请求侧那条守卫也看得见它——两处都登记（见 COVERED_REQUEST_ONLY）
        "ManualConfig",
        "FileEntry", "ReadFileResponse", "HexPage", "JarEntryContent",
        "PasteFilesResult", "PasteConflict",
        "ToolCommandResult", "ToolCommandLogLine", "ToolCommandLogBatchPayload",
        "RunningService", "ProcessStatus", "DeleteResult",
        // 端口冲突（启动前预检 + 失败卡片）：PID/进程名/路径都要原样到前端
        "PortConflict", "PortOccupant",
        "SearchResultItem", "SearchResponse",
        "FileChangeEvent", "FileChange", "TreeDirsChanged", "JarEntryInfo",
        "LogLine", "FailedService", "ServiceLogBatchPayload",
        // 崩溃自动重启通知（`service-auto-restart` 事件）
        "AutoRestartNotice",
        // 自制通知小窗的初始化脚本/更新事件载荷
        "NoticePayload",
        "Project", "ToolCommand", "OpenTool", "ServiceOpenToolBinding",
        "DetectedToolsResult",
        "Service", "ServiceTemplate", "ProjectDetail",
        "ImportTemplatesResult", "UpdateServiceResult", "StartProjectResult", "OpenToolUsage",
        // 服务启停统一工作流（ARCH-7②）：前端 processApi 的 invoke 返回值，MCP 同源
        "StartServiceOutcome", "StartProjectOutcome",
        // AI 规则（设置 > AI 规则）：invoke 返回值 + 历史列表项/历史全文
   "AiRulesView", "AiRulesHistoryItem", "AiRulesHistoryDetail",
   // 「本轮注入」查看入口：注入全文（现场摘要 + 上轮自检 + 知识目录）与规则版本概要
   "AiInjectionPreview", "AiRulePreview",
   // 项目知识库：list/upsert 的 invoke 返回值（随项目删除；AI 与界面共用字段）
        "ProjectKnowledge",
        // 项目知识库导入结果（insert/update/skip 计数出前端）
        "KnowledgeImportResult",
        // 豁免：`ExportedKnowledge` 是**导出压缩包内的 JSON 文件格式**（knowledge.json），
        // 只在导出/导入命令内部读写磁盘，不经 IPC 出前端；同时 derive Deserialize
        // （导入时读取），请求侧守卫也看得见它——两处登记
        "ExportedKnowledge",
        "NodeRuntimeStatus", "NodeVersionInfo", "NodeVersionIndex",
        "NvmCommandResult", "NvmInstallResult",
        // 开机启动的命令结果/状态（IPC 载荷）
        "BootRunnerStatus", "BootServiceStatus", "BootToggleResult",
        // BootManifest / BootService / BootRunnerState / BootServiceState / BootCommand /
        // BootCommandResult / LockInfo 已移到 `boot-core`（启动器与磁盘之间的文件格式，
        // 不经 Tauri IPC），因此不在本文件 `src/` 的扫描/覆盖范围内；
        // 前端看到的是上面的 BootRunnerStatus / BootServiceStatus / BootToggleResult。
        // 豁免：这两个是**模板导出文件的格式**，只在 export/import 命令内部读写磁盘，
        // 不经 invoke 出前端，因此没有 keys_of 断言。它们的字段用 camelCase 是为了
        // 文件给人看、可手工编辑——与"响应 DTO 一律 snake_case"不冲突（那条规则只管 IPC 载荷）
        "ExportedTemplate", "TemplateExportFile",
];

#[test]
fn test_every_serializable_struct_is_covered() {
    let found = scan_ipc_structs();
    assert!(
        found.serialize.len() >= 20,
        "扫描只找到 {} 个 Serialize 结构体，解析器很可能失效了（而非仓库里真这么少）",
        found.serialize.len()
    );

    let missing: Vec<&String> = found.serialize.iter().filter(|n| !COVERED_RESPONSE.contains(&n.as_str())).collect();
    assert!(
        missing.is_empty(),
        "以下 Serialize 结构体既没有契约断言、也没登记为豁免：{:?}\n\
         请在 `test_response_dtos_are_snake_case` 里补一条 `keys_of` 断言；\
         若它确实不是 IPC 载荷（不经 invoke/事件出前端），把它加进 COVERED_RESPONSE 并写明理由",
        missing
    );

    // 反向：清单里有、源码里已找不到的名字（更名或删除后忘了同步清单）
    let stale: Vec<&str> = COVERED_RESPONSE.iter().copied().filter(|n| !found.serialize.iter().any(|f| f == n)).collect();
    assert!(stale.is_empty(), "覆盖清单里的这些名字在源码中已不存在（更名/删除了？）：{:?}", stale);
}

/// ARCH-21：**请求侧**的同一套守卫。
///
/// 响应侧那条守卫此前把请求 DTO 整个漏掉了（判据是 `contains("Serialize")`，而
/// `Deserialize` 里那个 s 是小写），于是 `UpdateServiceParams` / `UpdateServiceTemplateParams` /
/// `CreateServiceTemplateParams` / `SaveOpenToolParams` 四个结构体**一个字段断言都没有**：
/// 把某个字段改名（或误删 `rename_all = "camelCase"`）不会红，前端传的字段被静默忽略，
/// 界面表现是"某个设置改了不生效"。这条把请求侧也变成一次显式决定。
#[test]
fn test_every_deserializable_struct_is_covered() {
    /// 只做**请求方向**的类型：有 `from_value` 断言（且断言到"值与默认不同"）
    const COVERED_REQUEST_ONLY: &[&str] = &[
        // 磁盘上的配置文件格式（同上）：不经 IPC，也不受"请求参数 camelCase"约束——
        // 它给人看、可手工编辑，字段名跟着 Rust 侧走
        "ManualConfig",
        "SearchParams",                    // ARCH-12：三个 default 字段的静默回落
        "AddServiceParams",
        "UpdateServiceParams",
        "UpdateServiceTemplateParams",
        "CreateServiceTemplateParams",
        "SaveOpenToolParams",
        // 以下不是 IPC 请求载荷：
        // - `ConflictPolicy`：前端弹框回传的策略枚举（`#[serde(rename_all = "lowercase")]`，
        //   没有 rename_all = "camelCase" 这条规则的适用面），它的取值由弹框三选一固定
        // - `ToolCommand`：DB TEXT 列里的 JSON 的元素类型，前端把整串原样存取
        // - `Entry`（`commands/node.rs::parse_index` 内的局部结构）：反序列化的是**网上拉来的**
        //   nodejs.org 版本索引 JSON——外部文件格式，字段名由对方决定，我们无权改
        // - `RunnerLockInfo`：runner 的单实例锁文件（pid + 启动时刻），只在磁盘上读写
        // - `LogsArgs` / `ServiceArgs` / `PrepareAddServiceArgs` / `UpdateServiceArgs` /
        //   `RestartAfterEditArgs` / `WaitArgs`：MCP 工具的 JSON-RPC 参数（不经 Tauri IPC，
        //   字段名由工具 schema 定义，不是 Tauri 的 camelCase 请求约定）
        // - `AiEditedPayload`：dsh 会话插件调 `/ai/edited` 的内部 HTTP 载荷（不经 Tauri IPC，
        //   字段名由插件与端点共同约定；前端永远不构造它）
        "ConflictPolicy", "ToolCommand", "Entry", "RunnerLockInfo", "LogsArgs", "ServiceArgs",
        "PrepareAddServiceArgs", "UpdateServiceArgs", "RestartAfterEditArgs", "AiEditedPayload",
        "WaitArgs", "InvokeArgs",
        // AI 规则相关的 MCP 工具参数（在 mcp.rs 内反序列化，不经 Tauri IPC；
        // 字段名由工具 schema 定义）
        "UpdateAiRulesArgs", "AppendAiRuleArgs",
        // 项目知识库的 MCP 工具参数（同样在 mcp.rs 内反序列化，不经 Tauri IPC）
    "GetProjectKnowledgeArgs", "UpsertProjectKnowledgeArgs", "VerifyProjectKnowledgeArgs", "DeleteProjectKnowledgeArgs",
        // 豁免：`ExportedKnowledge` 是压缩包内的 JSON 文件格式（见 COVERED_RESPONSE 的说明）
        "ExportedKnowledge",
    ];

    let found = scan_ipc_structs();
    assert!(
        found.deserialize.len() >= 5,
        "只扫到 {} 个 Deserialize 结构体，解析器很可能失效了",
        found.deserialize.len()
    );

    // 两个方向都 derive 的类型（Service/Project/… 既出前端也进库）已由响应侧清单覆盖，
    // 这里不重复要求——它们的方向规则是"响应 snake_case"，断言在 `test_response_dtos_are_snake_case`
    let missing: Vec<&String> = found
        .deserialize
        .iter()
        .filter(|n| !COVERED_REQUEST_ONLY.contains(&n.as_str()) && !COVERED_RESPONSE.contains(&n.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "以下 Deserialize 结构体没有契约断言、也没登记为豁免：{:?}\n\
         请在 `test_request_params_are_camel_case` 里补一条 `from_value` 断言\
         （断言「读到了与默认值不同的值」，只断言字段存在不够）；\
         若它不是 IPC 请求载荷（例如库里的 JSON 列格式），把它加进 COVERED_REQUEST_ONLY 并写明理由",
        missing
    );
}

/// ARCH-27：**可空字段必须仍然是可空的**，而且"有值时是什么类型"也要对得上。
///
/// 这几个字段前端都按"可能为空"写的（`?? null` / `?.` / 三段条件渲染），把 Rust 侧从
/// `Option<T>` 改成 `T` 不会触发任何编译或字段名错误，却会静默改变界面行为：
/// 例如 `followed_log` 变成空串时，右键菜单会拿空文件名渲染（它只判 `!= null`）。
#[test]
fn test_nullable_fields_stay_nullable_and_typed() {
    // 运行中服务：没在跟随日志文件时必须是 null（前端 `?? null` 后判断）
    let running = RunningService {
        service_id: "s1".into(), project_id: "p1".into(), followed_log: None, source: "local".into(),
        phase: "ready".into(), health_note: None, listening_ports: vec![8080],
    };
    assert_eq!(types_of(&running), vec![
        ("followed_log".to_string(), "null"),
        ("health_note".to_string(), "null"),
        ("listening_ports".to_string(), "array"),
        ("phase".to_string(), "string"),
        ("project_id".to_string(), "string"),
        ("service_id".to_string(), "string"),
        ("source".to_string(), "string"),
    ], "followed_log 为 None 时必须序列化成 null");
    let running2 = RunningService {
        service_id: "s1".into(), project_id: "p1".into(), followed_log: Some("C:/x.log".into()),
        source: "boot".into(), phase: "starting".into(), health_note: None, listening_ports: vec![],
    };
    assert_eq!(types_of(&running2).iter().find(|(k, _)| k == "followed_log").unwrap().1, "string",
        "有跟随文件时是字符串——前端据它显示文件名");

    // 失败服务：spawn 失败（进程没起来）时 exit_code 为 null
    let failed = FailedService {
        service_id: "s1".into(), service_name: "svc".into(), exit_code: None,
        timestamp: "t".into(), source: "local".into(),
        port_conflict: None, uptime_ms: None, crash_restart: true,
    };
    assert_eq!(types_of(&failed).iter().find(|(k, _)| k == "exit_code").unwrap().1, "null");

    // 工具命令结果：超时/被停止时没有退出码
    let result = ToolCommandResult { success: false, output: String::new(), exit_code: None };
    assert_eq!(types_of(&result).iter().find(|(k, _)| k == "exit_code").unwrap().1, "null");

    // 读文件响应：拿不到 mtime 时为 null（前端据此跳过"外部修改"检测）
    let read = ReadFileResponse {
        content: String::new(), is_binary: false, size: 0,
        line_ending: "lf".into(), encoding: "utf8".into(), modified: None,
    };
    assert_eq!(types_of(&read).iter().find(|(k, _)| k == "modified").unwrap().1, "null");
}

/// 审计：`#[tauri::command]` 与 `generate_handler!` 是两份手写清单——新增命令只写函数
/// 不注册，编译通过，运行时才报「命令未找到」。用源码扫描把两份绑在一起（参考 spawn_guard）。
#[test]
fn every_tauri_command_is_registered_in_generate_handler() {
    use std::collections::BTreeSet;
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut found: BTreeSet<String> = BTreeSet::new();
    fn visit(dir: &std::path::Path, found: &mut BTreeSet<String>) {
        for e in std::fs::read_dir(dir).expect("读 src 目录") {
            let p = e.expect("目录项").path();
            if p.is_dir() {
                visit(&p, found);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
                let src = std::fs::read_to_string(&p).expect("读 rs 文件");
                let lines: Vec<&str> = src.lines().collect();
                for i in 0..lines.len() {
                    if !lines[i].trim().starts_with("#[tauri::command") {
                        continue;
                    }
                    // fn 名在属性之后（可能隔着 #[allow(...)] / 注释 / 多行签名）
                    for raw in lines.iter().skip(i + 1).take(14) {
                        let t = raw.trim();
                        if let Some(pos) = t.find("fn ") {
                            let name: String = t[pos + 3..]
                                .chars()
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                .collect();
                            if !name.is_empty() {
                                found.insert(name);
                            }
                            break;
                        }
                        if !(t.starts_with("#[") || t.starts_with("//")) {
                            break;
                        }
                    }
                }
            }
        }
    }
    visit(std::path::Path::new(root), &mut found);
    assert!(found.len() >= 100, "扫描到的命令数异常少（{}）——扫描器失效？", found.len());

    let lib = std::fs::read_to_string(format!("{root}/lib.rs")).expect("读 lib.rs");
    let start = lib.find("generate_handler![").expect("找不到 generate_handler!");
    let block = &lib[start..];
    let end = block.find("])").expect("找不到 generate_handler! 结束");
    let mut registered: BTreeSet<String> = BTreeSet::new();
    for line in block[..end].lines() {
        let code = line.split("//").next().unwrap_or("");
        for part in code.split(',') {
            let p = part.trim();
            if p.is_empty() || p.starts_with("generate_handler") || p.contains('[') || p.contains(']') {
                continue;
            }
            if let Some(name) = p.rsplit("::").next() {
                registered.insert(name.trim().to_string());
            }
        }
    }
    let missing: Vec<&String> = found.difference(&registered).collect();
    assert!(
        missing.is_empty(),
        "以下 #[tauri::command] 未注册进 generate_handler!（调用时会报命令未找到）: {:?}",
        missing
    );
}

/// 审计：`json!` 内联载荷（不经 Serialize 结构体）此前完全在契约守卫视野外——
/// 改一个键名，Rust/TS 都能编译，界面只是静默收不到值。抽成函数后把字段钉住。
#[test]
fn inline_json_event_payloads_are_pinned() {
    let p = crate::mcp::self_check_event_payload("success", "标题", "说明");
    assert_eq!(keys_of(&p), sorted(&["ok", "level", "title", "detail"]));
    assert_eq!(p["ok"], serde_json::json!(true));
    let failed = crate::mcp::self_check_event_payload("error", "t", "d");
    assert_eq!(failed["ok"], serde_json::json!(false), "ok 只应看 level 是否为 success");

    let o = crate::commands::app::open_paths_event_payload("drop", Some(1.5), None);
    assert_eq!(keys_of(&o), sorted(&["kind", "x", "y"]));
    assert_eq!(o["kind"], serde_json::json!("drop"));
}

/// 审计：可序列化 **enum** 的文字值同样跨语言——`scan_ipc_structs` 只扫 struct，此前
/// 只有 `ConflictPolicy` 有线上取值测试。把 4 个对外枚举的 wire 值钉住。
#[test]
fn serializable_enum_wire_values_are_pinned() {
    use crate::commands::fileops::{PasteFilesResult, PasteResponse};
    use crate::core::boot::BootMode;
    use crate::core::runtime::{RuntimeSource, TransferKind};
    assert_eq!(serde_json::to_value(BootMode::S4u).unwrap(), serde_json::json!("s4u"));
    assert_eq!(serde_json::to_value(BootMode::Password).unwrap(), serde_json::json!("password"));
    assert_eq!(serde_json::to_value(RuntimeSource::Manual).unwrap(), serde_json::json!("manual"));
    assert_eq!(serde_json::to_value(RuntimeSource::Private).unwrap(), serde_json::json!("private"));
    assert_eq!(serde_json::to_value(TransferKind::Export).unwrap(), serde_json::json!("export"));
    assert_eq!(serde_json::to_value(TransferKind::Import).unwrap(), serde_json::json!("import"));

    // 内部 tag（status）+ rename_all lowercase：前端按这两处取值分支
    let conflict = PasteResponse::Conflict { conflicts: vec![], sources: vec!["a".into()] };
    let v = serde_json::to_value(&conflict).unwrap();
    assert_eq!(v["status"], serde_json::json!("conflict"));
    assert_eq!(keys_of(&v), sorted(&["status", "conflicts", "sources"]));

    let done = PasteResponse::Done(PasteFilesResult {
        created: vec![], failed: vec![], skipped: vec![], replaced: vec![], skipped_by_user: vec![],
    });
    let v = serde_json::to_value(&done).unwrap();
    assert_eq!(v["status"], serde_json::json!("done"));
    assert!(keys_of(&v).contains(&"created".to_string()), "{:?}", keys_of(&v));
}

/// 审计 ARCH-1：生产代码的 SQL 只允许写在 `database/` 仓储层。
///
/// 数据访问层重构已完成（原 17 个持 SQL 的文件 → 0 个例外）：`LEGACY_SQL_FILES` 已清空，
/// 新代码若在 `database/` 外写 SQL 会直接失败。守卫按 `#[cfg(test)]` 截断 + 跳过注释行。
#[test]
fn sql_only_lives_in_database_or_legacy_allowlist() {
    // 已清零（最后迁移：commands/service.rs → database/service_store.rs）。
    // 保留空名单 + 下面的「名单不腐烂」断言：任何例外都必须显式登记、并随迁移删掉。
    const LEGACY_SQL_FILES: &[&str] = &[];
    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).expect("读 src 目录") {
            let p = e.expect("目录项").path();
            if p.is_dir() {
                collect(&p, out);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut files = Vec::new();
    collect(std::path::Path::new(root), &mut files);
    let patterns = [
        "SELECT ", "INSERT ", "UPDATE ", "DELETE FROM", "CREATE TABLE", "PRAGMA ",
        "ON CONFLICT", "ALTER TABLE",
    ];
    let mut violations: Vec<String> = Vec::new();
    let mut seen_legacy: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for f in &files {
        let rel = f
            .strip_prefix(root)
            .expect("prefix")
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with("database/") {
            continue;
        }
        let src = std::fs::read_to_string(f).expect("读 rs 文件");
        // 只看生产代码：约定测试模块在文件末尾的 #[cfg(test)] 之后
        let prod = match src.find("#[cfg(test)]") {
            Some(i) => &src[..i],
            None => &src[..],
        };
        let hits = prod
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.starts_with("//") && patterns.iter().any(|p| l.contains(p))
            })
            .count();
        if hits == 0 {
            continue;
        }
        if LEGACY_SQL_FILES.contains(&rel.as_str()) {
            seen_legacy.insert(rel);
        } else {
            violations.push(format!("{rel}（{hits} 处）"));
        }
    }
    assert!(
        violations.is_empty(),
        "生产代码里出现了 database/ 之外的 SQL（请写进 database/ 仓储）: {:?}",
        violations
    );
    let stale: Vec<&str> = LEGACY_SQL_FILES
        .iter()
        .filter(|f| !seen_legacy.contains(**f))
        .copied()
        .collect();
    assert!(
        stale.is_empty(),
        "这些文件已无生产 SQL，请从 LEGACY_SQL_FILES 删除: {:?}",
        stale
    );
}
