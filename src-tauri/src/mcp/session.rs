//! MCP 会话生命周期：`McpHandle`（Drop 清理）、启动本地 streamable-http 服务、
//! 写 dsh patch 文件、按改动文件重启服务。
//! 从 mcp.rs 拆出。
use super::*;

/// MCP 服务句柄：随 `AiSession` 存放，drop 即收尾。
pub struct McpHandle {
    patch_path: PathBuf,
    /// 会话级 dsh 插件文件（回合结束上报改动 / 知识库注入），与 patch 一起清理
    plugin_paths: Vec<PathBuf>,
    cancel: CancellationToken,
}

impl McpHandle {
    /// 本次会话的 patch 文件路径（交给 dsh 的 `--patch`）。
    pub fn patch_path(&self) -> &Path {
        &self.patch_path
    }
}

impl Drop for McpHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        let paths = std::iter::once(&self.patch_path).chain(self.plugin_paths.iter());
        for path in paths {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log::warn!(
                    "[mcp] 清理会话文件失败（{}）: {}",
                    path.display(),
                    e
                ),
            }
        }
    }
}

/// 启动本次 AI 会话的 MCP 服务并生成 patch 文件。
///
/// 返回的句柄必须挂到 `AiSession` 上；调用方若启动 dsh 失败，句柄会随局部变量
/// drop，服务与 patch 文件一起回收。
pub(crate) fn start_session(
    app: &tauri::AppHandle,
    cwd: Option<&str>,
) -> Result<McpHandle, String> {
    let project = resolve_bound_project(app, cwd);
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );

    // 先绑定端口再写 patch：端口拿到之前写出的 patch 只会指向一个不存在的服务。
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("MCP 服务绑定本机端口失败: {}", e))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("MCP 监听端口设置非阻塞失败: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取 MCP 服务端口失败: {}", e))?
        .port();
    let (patch_path, plugin_paths) = write_patch_file(port, &token, cwd)?;

    let cancel = CancellationToken::new();
    let server_app = app.clone();
    let server_project = project.clone();
    let server_token = token.clone();
    let server_cancel = cancel.clone();
    // cwd 是借用的 &str，不能带进 'static 的后台任务：注入槽位的键先算成 String
    let injection_key = crate::core::ai::cwd_key(cwd);
    // 句柄不参与生命周期（关停由 cancel 控制）；绑定到 `_` 前缀变量，避免
    // clippy 把"丢弃 future"误判成漏掉 await。
    let _server_task = tauri::async_runtime::spawn(async move {
        // std → tokio 监听器：这里已经在 runtime 上下文里，转换失败通常意味着
        // 端口被别的进程抢走或句柄失效；只留日志，dsh 侧会表现为"工具不可用"。
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(l) => l,
            Err(e) => {
                log::error!("[mcp] 转换监听端口失败: {}", e);
                return;
            }
        };
        // non_exhaustive：不能写结构体字面量，只能在 Default 上改公开字段
        let mut config = StreamableHttpServerConfig::default();
        config.cancellation_token = server_cancel.clone();
        // MCP 客户端工厂与 AI 回合结束端点各拿一份克隆：两者都必须存活到会话结束。
        let service_app = server_app.clone();
        let service_project = server_project.clone();
        let service: StreamableHttpService<NexusMcpServer, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(NexusMcpServer::new(service_app.clone(), service_project.clone())),
                Default::default(),
                config,
            );
        // 自检结果槽位随服务存活：会话结束（或重建）即丢弃。
        // 同一个 Arc 也挂进 AppState.ai_injection（按 cwd 分槽，「本轮注入」查看入口用）——
        // 共享而非副本，`/ai/edited` 写入后查看端立刻看到；同 cwd 新会话覆盖旧槽位，
        // 别的项目的槽位互不影响（多项目会话并存）。
        let self_check_slot = SelfCheckSlot::default();
        {
            let state = server_app.state::<crate::AppState>();
            let key = injection_key;
            if let Ok(mut injection) = state.ai_injection.lock() {
                injection.insert(
                    key,
                    crate::mcp::AiInjectionSlot {
                        project_id: server_project.as_ref().map(|p| p.id.clone()),
                        self_check: self_check_slot.clone(),
                    },
                );
            };
        }
        let ai_state = (server_app.clone(), server_project.clone(), self_check_slot);
        let router = axum::Router::new()
            .nest_service("/mcp", service)
            // dsh 插件在 `agent/turn-stopping` 时调用：AI 改完代码、回合关闭前，
            // 由 Nexus 按改动文件重启 mode=3 服务。同一 Bearer token，只对本会话生效。
            .route("/ai/edited", axum::routing::post(ai_edited_handler))
            // dsh 注入插件在每次组装提示时调用：项目现场摘要 + 上一轮自检 + 知识目录
            .route("/ai/knowledge", axum::routing::post(ai_knowledge_handler))
            .with_state(ai_state)
            // Bearer 校验：端口在回环上，本机其它进程理论上可访问；token 每次会话随机，
            // 且只写进 dsh 的会话级 patch 文件。失败一律 401，不暴露任何服务信息。
            .layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let expected = server_token.clone();
                    async move {
                        if bearer_matches(req.headers(), &expected) {
                            next.run(req).await
                        } else {
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::UNAUTHORIZED)
                                .body(axum::body::Body::empty())
                                .expect("静态响应构造不会失败")
                        }
                    }
                },
            ));
        log::info!(
            "[mcp] 工具服务已启动: http://127.0.0.1:{}/mcp（回合结束钩子: /ai/edited）",
            port
        );
        if let Err(e) = axum::serve(listener, router)
            .with_graceful_shutdown(async move { server_cancel.cancelled().await })
            .await
        {
            log::error!("[mcp] 工具服务异常退出: {}", e);
        }
        log::info!("[mcp] 工具服务已停止");
    });

    log::info!(
        "[mcp] 会话绑定项目: {}",
        project
            .as_ref()
            .map(|p| format!("{} ({})", p.name, p.id))
            .unwrap_or_else(|| "（未绑定，服务类工具将拒绝执行）".to_string())
    );
    Ok(McpHandle {
        patch_path,
        plugin_paths,
        cancel,
    })
}

/// 生成 dsh 会话 patch 的内容（MCP 客户端 + 回合结束插件）。
///
/// 抽成纯函数便于单测；Cordis patch 的 `- insert:` 语法是硬要求，
/// 少一层缩进/写错 entry 会让整个会话启动失败。
pub(super) fn build_patch_body(
    port: u16,
    token: &str,
    plugin_url: &str,
    knowledge_url: &str,
    cwd: &str,
) -> String {
    let yaml = |s: &str| s.replace('\'', "''");
    format!(
        "# Nexus 生成（会话级 MCP 工具入口 + 回合结束重启钩子）：dsh 停止时自动删除，请勿手改。\n\
         - insert:\n\
         \x20   - id: mcp-nexus\n\
         \x20     name: '@deepseek-ai/dsh-mcp-client'\n\
         \x20     config:\n\
         \x20       serverName: nexus\n\
         \x20       transport: streamable-http\n\
         \x20       url: http://127.0.0.1:{port}/mcp\n\
         \x20       headers:\n\
         \x20         Authorization: 'Bearer {token}'\n\
         \x20       toolCallTimeoutMs: 600000\n\
         \x20       failOnStartupError: false\n\
         \x20   - id: nexus-ai-restart\n\
         \x20     name: '{plugin_url}'\n\
         \x20     config:\n\
         \x20       url: http://127.0.0.1:{port}/ai/edited\n\
         \x20       token: '{token}'\n\
         \x20       cwd: '{cwd}'\n\
         \x20   - id: nexus-project-knowledge\n\
         \x20     name: '{knowledge_url}'\n\
         \x20     config:\n\
         \x20       url: http://127.0.0.1:{port}/ai/knowledge\n\
         \x20       token: '{token}'\n",
        plugin_url = yaml(plugin_url),
        knowledge_url = yaml(knowledge_url),
        cwd = yaml(cwd),
    )
}

/// 生成 dsh 的会话级 patch（`--patch` 覆盖层）与会话插件文件。
///
/// 文件名带 pid + 随机后缀：`patchReload: live` 下固定文件名会被后启动的实例
/// 覆盖（安装版与 dev 版并存是实测过的场景），导致旧会话热重载到新端口。
pub(super) fn write_patch_file(
    port: u16,
    token: &str,
    cwd: Option<&str>,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let dir = crate::data_dir().join("ai");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建 MCP 配置目录失败（{}）: {}", dir.display(), e))?;
    let nonce = uuid::Uuid::new_v4().simple();
    let pid = std::process::id();
    let restart_path = dir.join(format!("nexus-ai-restart-{pid}-{nonce}.js"));
    let knowledge_path = dir.join(format!("nexus-knowledge-{pid}-{nonce}.js"));
    let path = dir.join(format!("nexus-mcp-{pid}-{nonce}.yml"));

    let write_plugin = |p: &PathBuf, source: &str| -> Result<(), String> {
        std::fs::write(p, source)
            .map_err(|e| format!("写入会话插件失败（{}）: {}", p.display(), e))
    };
    write_plugin(&restart_path, include_str!("../scripts/nexus_ai_restart.js"))?;
    if let Err(e) = write_plugin(&knowledge_path, include_str!("../scripts/nexus_project_knowledge.js")) {
        let _ = std::fs::remove_file(&restart_path);
        return Err(e);
    }

    // Windows 路径 → file URL。插件内容里没有 import，Cordis 用原生 ESM 直接加载。
    let to_file_url = |p: &PathBuf| {
        format!(
            "file:///{}",
            p.to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
                .replace(' ', "%20")
        )
    };
    let cwd = cwd.unwrap_or("").replace('\\', "/");
    let body = build_patch_body(port, token, &to_file_url(&restart_path), &to_file_url(&knowledge_path), &cwd);
    if let Err(e) = std::fs::write(&path, body) {
        // patch 没写成，插件文件不能留下（否则下次启动清理前会多两个孤儿文件）
        let _ = std::fs::remove_file(&restart_path);
        let _ = std::fs::remove_file(&knowledge_path);
        return Err(format!("写入 MCP patch 文件失败（{}）: {}", path.display(), e));
    }
    Ok((path, vec![restart_path, knowledge_path]))
}

/// 清理上次进程遗留的 MCP patch 文件（内含一次性 Bearer token）。
///
/// 正常路径由 `McpHandle::drop` 删除；进程被强杀/崩溃/开发热重启时走不到。
/// 按文件名中的 pid 判活：**只删进程已不存在的那份**——本机可能同时跑着安装版与
/// dev 版（实测过），另一个实例的 patch 可能正要被它自己启动的 dsh 读取。
/// pid 被无关进程复用时只会"多留一个文件"，不会误删活实例的配置。
#[cfg(windows)]
pub(crate) fn cleanup_stale_patch_files() {
    let dir = crate::data_dir().join("ai");
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name
            .strip_prefix("nexus-mcp-")
            .or_else(|| name.strip_prefix("nexus-ai-restart-"))
            .or_else(|| name.strip_prefix("nexus-knowledge-"))
        else { continue };
        if !(name.ends_with(".yml") || name.ends_with(".js")) { continue; }
        let Some(pid) = rest.split('-').next().and_then(|s| s.parse::<u32>().ok()) else { continue };
        // 句柄身份不受 pid 复用影响；查不到（进程已退出/无权限）按"已退出"处理。
        // 这些文件只在启动时被读一次，误删活实例的文件的唯一后果是它本次 MCP 不可用
        let owner_alive = crate::core::winproc::OwnedProcess::open(pid)
            .map(|p| p.is_alive())
            .unwrap_or(false);
        if owner_alive {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => log::info!("[mcp] 已清理遗留会话文件: {}", name),
            Err(e) => log::warn!(
                "[mcp] 清理遗留会话文件失败（{}）: {}",
                entry.path().display(),
                e
            ),
        }
    }
}

/// 会话 cwd → 所属项目。取**最长前缀**：cwd 可能是项目下的服务工作目录。
pub(super) fn resolve_bound_project(app: &tauri::AppHandle, cwd: Option<&str>) -> Option<BoundProject> {
    let cwd = cwd?;
    let target = normalize_path(cwd);
    let state = app.state::<AppState>();
    let projects = match state.db.list_project_refs() {
        Ok(p) => p,
        Err(e) => {
            // 不能静默降级成"未绑定项目"：那会让服务类工具报出误导性的原因
            log::warn!("[mcp] 解析会话所属项目失败: {}", e);
            return None;
        }
    };
    projects
        .into_iter()
        .filter(|p| {
            let path = normalize_path(&p.path);
            target == path || target.starts_with(&(path + "\\"))
        })
        .max_by_key(|p| normalize_path(&p.path).len())
        .map(|p| BoundProject { id: p.id, name: p.name, path: p.path })
}

/// Windows 路径归一化：分隔符统一、大小写统一、去尾部反斜杠（`C:\` 保留）。
pub(super) fn normalize_path(s: &str) -> String {
    let mut n = s.trim().replace('/', "\\").to_lowercase();
    while n.len() > 3 && n.ends_with('\\') {
        n.pop();
    }
    n
}

/// 一个服务的监听配置命中了哪些改动文件（只做路径匹配，不看运行态）。
///
/// 与文件监听共用 `ServiceWatchConfig::matches_path`：前缀、include、exclude 的
/// 语义必须完全一致，否则「监听会触发的改动」与「AI 修改后重启的改动」会分叉。
pub(super) fn affected_files_for_watch_config(
    watch_paths: &str,
    watch_include: &str,
    watch_exclude: &str,
    changed: &[PathBuf],
) -> Result<Vec<String>, String> {
    let paths: Vec<String> = serde_json::from_str(watch_paths)
        .map_err(|e| format!("监听路径配置格式错误: {}", e))?;
    if paths.is_empty() { return Ok(Vec::new()); }
    let include: Vec<String> = watch_include.lines()
        .map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let exclude: Vec<String> = watch_exclude.lines()
        .map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let cfg = crate::core::file_watcher::ServiceWatchConfig::new(
        String::new(), String::new(), paths, include, exclude, 3,
    );
    Ok(changed.iter()
        .filter(|p| cfg.matches_path(p))
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect())
}

/// 把改动文件映射到 mode=3 的服务并逐个重启。
///
/// MCP 工具 `restart_services_after_edit` 与 dsh 回合结束钩子（`/ai/edited`）共用：
/// 匹配/跳过/重启规则只有一份。`source` 只用于日志区分是谁触发的。
pub(super) async fn restart_services_for_changed_files(
    app: &tauri::AppHandle,
    project: &BoundProject,
    changed_files: &[String],
    source: &str,
) -> Result<Value, String> {
    if changed_files.is_empty() {
        return Ok(json!({
            "ok": true,
            "restarted": [],
            "skipped": [],
            "failed": [],
            "note": "没有传入改动文件，未重启任何服务",
        }));
    }
    if changed_files.len() > RESTART_AFTER_EDIT_MAX_FILES {
        return Err(format!(
            "changed_files 最多 {} 个（本次 {} 个）；请只传本轮实际修改的文件",
            RESTART_AFTER_EDIT_MAX_FILES,
            changed_files.len()
        ));
    }

    // 绝对路径原样使用；相对路径按项目根目录解析。去重按统一分隔符的字符串。
    let mut changed: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in changed_files {
        let trimmed = raw.trim();
        if trimmed.is_empty() { continue; }
        let path = PathBuf::from(trimmed);
        let path = if path.is_absolute() {
            path
        } else {
            Path::new(&project.path).join(path)
        };
        let key = path.to_string_lossy().replace('\\', "/");
        if seen.insert(key) {
            changed.push(path);
        }
    }
    if changed.is_empty() {
        return Ok(json!({
            "ok": true,
            "restarted": [],
            "skipped": [],
            "failed": [],
            "note": "changed_files 里没有有效路径，未重启任何服务",
        }));
    }

    let state = app.state::<AppState>();
    let services = state.db.with_conn(|conn| {
        crate::database::query_services_by_project(conn, &project.id)
    })?;
    let status = crate::commands::process::get_running(app.clone()).await?;
    // starting 的服务可能正在构建；重启会杀掉构建，跳过等它先落定。
    let phases: HashMap<String, String> = status
        .running
        .iter()
        .filter(|r| r.project_id == project.id)
        .map(|r| (r.service_id.clone(), r.phase.clone()))
        .collect();

    let mut restarted = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();

    for svc in services.into_iter().filter(|s| s.enabled && s.restart_mode == 3) {
        let matched = match affected_files_for_watch_config(
            &svc.watch_paths, &svc.watch_include, &svc.watch_exclude, &changed,
        ) {
            Ok(v) => v,
            Err(e) => {
                skipped.push(json!({
                    "id": svc.id, "name": svc.name,
                    "reason": e,
                }));
                continue;
            }
        };
        if matched.is_empty() { continue; }
        let sample: Vec<String> = matched.iter()
            .take(RESTART_AFTER_EDIT_SAMPLE_FILES).cloned().collect();

        match phases.get(&svc.id).map(String::as_str) {
            None => {
                skipped.push(json!({
                    "id": svc.id, "name": svc.name,
                    "reason": "未运行（本工具只重启正在运行的服务；若刚修复了它的启动失败，请调用 restart_service）",
                    "matched_count": matched.len(),
                    "matched_files": sample,
                }));
                continue;
            }
            Some("starting") => {
                skipped.push(json!({
                    "id": svc.id, "name": svc.name,
                    "reason": "仍在启动/构建中，已跳过以避免打断构建；可稍后再次调用",
                    "matched_count": matched.len(),
                    "matched_files": sample,
                }));
                continue;
            }
            Some(_) => {}
        }

        // 改代码后的重启必须重新构建（编译型服务启动跑的是产物）；
        // 与前端「重启」（纯重启）区分，见 restart_service 的说明
        match crate::commands::process::build_and_restart_service(app.clone(), svc.id.clone()).await {
            Ok(()) => {
                log::info!(
                    "[mcp] {} 重启服务 {} ({})，命中 {} 个文件（样例 {}）",
                    source, svc.name, svc.id, matched.len(),
                    matched.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
                );
                restarted.push(json!({
                    "id": svc.id, "name": svc.name,
                    "matched_count": matched.len(),
                    "matched_files": sample,
                }));
            }
            Err(e) => {
                log::warn!("[mcp] {} 重启服务 {} ({}) 失败: {}", source, svc.name, svc.id, e);
                failed.push(json!({
                    "id": svc.id, "name": svc.name,
                    "error": e.message,
                    "error_code": e.code,
                    "matched_count": matched.len(),
                }));
            }
        }
    }

    let note = if !failed.is_empty() {
        "部分服务重启失败，详见 failed；可查看日志后修复并调用 restart_service 重试"
    } else if !restarted.is_empty() {
        "重启已发起；构建可能需要时间，需要确认时调用 wait_for_ready"
    } else if !skipped.is_empty() {
        "命中的服务都没有实际重启；详见 skipped"
    } else {
        "传入的文件没有命中任何开启「AI 修改后重启」的服务（检查服务的监听路径）"
    };
    Ok(json!({
        "ok": failed.is_empty(),
        "project": { "id": project.id, "name": project.name },
        "changed_files": changed.len(),
        "restarted": restarted,
        "skipped": skipped,
        "failed": failed,
        "note": note,
    }))
}

// ── MCP server ────────────────────────────────────────────────
