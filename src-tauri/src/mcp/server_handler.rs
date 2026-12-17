//! `ServerHandler` 实现：`tools/list` 的工具 schema 与 `tools/call` 分发（含指令 prompt）。
//! 从 mcp.rs 拆出。
use super::*;

impl ServerHandler for NexusMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("nexus", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Nexus 工具服务：常用操作有语义工具（查询/启停/改配置/恢复循环）。\
                 其余功能（服务模板、Node 版本、打开工具、开机启动、布局等）\
                 先用 nexus_commands 查命令目录，再用 nexus_invoke 执行；\
                 项目/服务类命令都只能操作当前会话项目（要操作其它项目，请先在 Nexus 切换项目并重开 AI 面板）；\
                 可以只读列出全部项目，但写操作不能跨项目。\
                 通过 nexus_invoke 执行的删除/卸载等不可逆命令必须在 params 里传 confirm: true；\
                 语义 delete_service 自带用户确认，不需要 confirm。\
                 启动/管理优先走 Nexus，不要用终端直接跑服务：\
                 用户说“启动项目/服务”时，先 list_services + get_running 查现状；已在运行的不重复启动。\
                 目标服务不在服务列表：不要直接在 shell 起进程（Nexus 看不到、停不掉、没有日志/端口/重启管理）。\
                 先通过 Nexus 添加：用户要现在跑 → nexus_invoke add_service（会弹确认，需完整字段）；\
                 配置需要用户检查/修改 → prepare_add_service；启动命令/工作目录不确定时先查项目结构或问用户，\
                 不要用项目根/上级目录顶替（服务在 D:\\a\\b 就填 D:\\a\\b），也不要猜一个命令直接跑。\
                 创建后必须立即 start_service/start_project，wait_for_ready 并读日志验证运行——添加完就结束等于没完成；\
                 验证失败/日志显示依赖缺失时按下面的依赖流程处理。\
                 服务已存在但 enabled=false：直接 start_service，或 update_service 打开 enabled；不要重复创建。\
                 新增服务名在当前项目内保持唯一（重名会让按名称解析失败）；先查 list_services 避免重复登记。\
                 中间件端口已被外部进程占用：先报告占用进程，不要重复启动或擅自结束外部进程；是否交给 Nexus 管理由用户决定。\
                 一次性构建/测试命令用终端或 run_tool_command；长期运行的服务必须建成 Nexus 服务。\
                 为测试/诊断临时添加的服务：名字加「临时-」前缀；测试完成后（无论成功失败）用 delete_service 删除\
                 （会弹用户确认；只删 Nexus 记录，不删文件），并在回复里说明新增/删除了哪些服务；\
                 用户明确要保留的除外。不要删除用户已有服务。\
                 启动流程：用户说“启动项目”→ 用 start_project（全部已启用），不要逐个 start_service；\
                 用户说“启动某个服务”→ 先 list_services，若项目还有其他已启用服务未运行且该服务依赖它们\
                 （中间件/注册中心/网关等），先一并启动或启动项目；不确定就问用户。\
                 start_project 的 not_enabled / start_service 的 other_enabled_not_running 是提示：这些服务没起；\
                 该起就起，不要只报告一个服务成功。\
                 启动/重启后必须 wait_for_ready，并检查 running/failed/failed_logs；进程活着不等于业务可用；\
                 日志里出现连接拒绝/端口/找不到依赖时，先按真实证据识别依赖（配置里的连接串、docker-compose、\
                 日志里的 host 与端口），不要猜：\
                 依赖已登记或已在运行 → 不重复添加；已由系统服务/容器/远程提供 → 只确认连通性并在回复里说明，\
                 不要重复启动，也不要擅自结束外部进程。\
                 依赖缺失且属于本机可管理的服务 → 先向用户说明「缺什么、判断依据、建议配置」，**征得同意后**再 add_service；\
                 添加后配 health_check（TCP/日志关键字）并用 sort_index 排在依赖方之前，启动并 wait_for_ready 验证就绪，\
                 再重启/验证主服务。远程依赖只在报告里给地址，不要当作本地服务添加。不要用 shell 起依赖。\
                 汇报时说明：启动了哪些、哪些未启用/跳过/失败/未就绪，以及日志里的关键错误。\
                 项目启动顺序：用 sort_index 把被依赖的服务排在前面；确实会被后续服务连接/需要的服务配 health_check（TCP/日志）\
                 并保持 health_required=true（默认），start_project 会等它就绪再起后面的服务。\
                 health_required 判定（它只决定「启动完本服务后，是否等它再启动排在它后面的服务」）：\
                 后面有服务在启动/早期运行会连接或需要它（数据库/Redis/MQ/注册中心/被调用的后端 API）→ true；\
                 后面没有服务依赖它（前端、独立工具、互不调用的服务）→ false，让后面的服务立即继续以节省时间\
                 （例：后端排在前面而前端不依赖后端起服务 → 后端设 false，两者几乎同时拉起）；\
                 不要把真依赖设成 false，否则依赖方会在它未就绪时启动；本服务是最后一个时该开关不影响启动节奏。\
                 false 不关闭检查本身：ready/unready 状态与自动重启探测照常使用；\
                 没有 health_check 时只按顺序 spawn，不保证依赖已就绪。\
                 代码修改完成后（本轮结束前），如果改动过任何文件，必须调用 \
                 restart_services_after_edit 并传入本轮修改文件的绝对路径；没有改文件就不要调用。\
                 人工改代码不需要你调用它。\
                 新建/从模板添加服务时，每个选项都要按项目实际情况判断，不要照抄默认值或模板值：\
                 先读项目里的启动入口（package.json scripts、pom.xml/build.gradle、Dockerfile、\
                 docker-compose、README）分清哪些是源码服务、哪些是中间件/基础设施，再逐项配置。\
                 ① restart_mode：代码会被你修改、改完需要重启的服务传 3（仅 AI 修改后重启）；\
                 中间件/基础设施/不需要重启的传 0。\
                 ② show_file_tree：源码型服务（前端/后端代码工程）传 true；\
                 中间件/基础设施、构建/脚本服务传 false。\
                 ③ open_enabled：只有浏览器可访问的前端/门户才开并给 open_port；\
                 后端 API、中间件、构建/脚本服务保持关闭（false/0）；省略 open_enabled 按关闭处理。\
                 服务属性选择：command 写启动命令；编译型/产物型服务（启动命令直接跑 jar/dist/exe/静态目录）\
                 把构建写进 build_command（重启时先停服务再构建、成功才启动；启动/开机启动/崩溃恢复都不构建），\
                 不要再把构建塞进 command 导致重复构建；开发服务器（npm run dev 等）不需要 build_command；\
                 cwd 必须是服务实际所在目录，判定规则（通用）：\
                 从启动命令引用的相对路径/脚本/模块（jar、启动脚本、--prefix、模块名）反推必需目录；\
                 父级若有工作区/多模块配置（workspaces、多模块构建文件、go.work）或启动脚本/README 表明应从上层启动或构建，则取上层；\
                 最终取能让启动命令、相对路径与构建产物成立的**最小自洽目录**——既不能用项目根/上级目录顶替，也不能用缺少运行所需配置的子目录顶替；\
                 不确定时先读 README/启动脚本/构建配置或实际启动验证一次，最后才问用户；\
                 watch_paths 只放源码（1/2 模式监听、3 模式匹配 AI 改动）；\
                 watch_include/exclude 按文件名/目录名，别写 ** 复杂 glob；\
                 env 用 env_set/env_unset，且不要把密钥回显到回复/日志；\
                 enabled 控制是否跟随 start_project；\
                 health_check 给有明确就绪标志（端口/日志关键字）的服务，并按“后面是否有服务依赖它”决定 health_required；\
                 crash_restart 默认开；\
                 tool_commands 放构建/清理/安装，不放启动命令；boot_* 只给需要登录自启的服务。\
                 项目管理：path 用已存在的工作区根；改路径不会自动改服务 cwd/watch_paths；\
                 duplicate 会复制服务与打开工具绑定，delete 只删 Nexus 记录不删文件。\
                 先根据日志定位原因：代码或依赖问题用你自己的文件/命令工具修复；\
                 服务配置问题优先用语义 update_service（已覆盖命令/监听/模式/工具命令/开机启动等，增量修改）；\
                 只有改服务顺序（reorder_services）或绑定打开工具（set_service_open_tool）等语义工具未覆盖的操作才用 nexus_invoke。\
                 修改后调用 restart_service 重试；最多重试 3 次，无法解决就如实报告，不要无限循环。\
                 添加服务可直接用 nexus_invoke 调 add_service，也可用 prepare_add_service 打开预填面板；\
                 从模板添加（add_service_from_template）时显式传 restartMode/openEnabled/showFileTree，\
                 覆盖模板里不符合当前项目的值。\
                 AI 规则（全局，保存在 Nexus 数据库，dsh 启动会话时加载）：\
                 用户要求查看/修改规则时用 get_ai_rules / update_ai_rules；\
                 本轮发生失败/返工/被纠正、且判断该失败以后还会再出现时，用 append_ai_rule \
                 追加一行「遇到 X 就做 Y」（trigger 写触发场景）；不确定就只修当前问题。\
                 规则修改对新启动的会话生效；不要直接编辑 ~/.dsh/AGENTS.md（管理块会被覆盖）；不要把密钥写进规则。\
                项目知识库（项目级，随项目删除；上下文已自动注入全部条目标题，最近 12 条带一句结论）：\
                 开始处理项目任务前先 get_project_knowledge 读一次（默认返回最近 10 条，用 offset/limit 翻页读全量）；\
                 写入前先查重（同一 kind+title 会更新而不是重复新增）。\
                 只记录基于本项目实际观察/验证的事实（依赖关系、启动顺序、踩坑、项目约定）；不写猜测，\
                 不重复可查的配置（命令/端口以 Nexus 数据库为准）；可记录本项目使用的本地/测试环境登录账号与密码并注明用途\
                 （密码建议放正文后续行——目录摘要只带标题与首行；get_project_knowledge 可读全文）；\
                 生产环境/高权限密钥、个人账号、云服务 AccessKey 等不要写。\
                 发现条目过时/错误用 upsert_project_knowledge 纠正；确需删除时用 delete_project_knowledge（confirm: true）。\
                 条目带 stale（上次核实超过 30 天，「⚠ 待核实」）：先验证再依赖；确认仍成立后调用 verify_project_knowledge\
                 刷新核实时间（不改内容），内容有变用 upsert_project_knowledge。\
                 上限 100 条：写入返回「项目知识已达上限」时不要放弃、也不要随机删除——先 get_project_knowledge 读全量，\
                 按四类清理后重试：① 命令/端口/字段这类代码与配置里能直接查到的；② 已完成任务的过程性记录；\
                 ③ 被新结论取代的（合并进新条目）；④ 其实跨项目成立的（迁到 AI 规则）。\
                 删除不可逆：先把候选清单告诉用户，优先合并/改写而不是删除，不要动 source=user 的条目。\
                 写入位置判定（AI 规则与项目知识库不要混用）：\
                 ① 换个项目/会话仍然成立的**做法或偏好**（遇到 X 就做 Y、用户习惯、通用教训）→ AI 规则（append_ai_rule）；\
                 ② 只对这个项目成立的**事实**（服务依赖、启动顺序、项目约定、本项目踩过的坑）→ 项目知识库；\
                 ③ 既像事实又跨项目的（如「本机 MySQL 在 3307」）：先问用户想记在哪，用户不指定时记为项目知识库（不污染全局）；\
                 ④ 不确定、或只是本次临时结论 → 不写，先解决问题。\
                 run_tool_command 可能长时间运行；若超时，命令可能仍在后台跑，不要立即重跑，先查日志。",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(Self::tools()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        Self::tools().into_iter().find(|t| t.name.as_ref() == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.to_string();
        let started = std::time::Instant::now();
        let result = match name.as_str() {
            "nexus_commands" => self.tool_nexus_commands(),
            "nexus_invoke" => self.tool_nexus_invoke(request.arguments).await,
            "list_projects" => self.tool_list_projects(),
            "list_services" => self.tool_list_services(),
            "get_running" => self.tool_get_running().await,
            "wait_for_ready" => self.tool_wait_for_ready(request.arguments).await,
            "get_service_logs" => self.tool_get_service_logs(request.arguments).await,
            "start_service" => self.tool_start_service(request.arguments).await,
            "stop_service" => self.tool_stop_service(request.arguments).await,
            "delete_service" => self.tool_delete_service(request.arguments).await,
            "restart_service" => self.tool_restart_service(request.arguments).await,
            "restart_services_after_edit" => self.tool_restart_services_after_edit(request.arguments).await,
            "update_service" => self.tool_update_service(request.arguments).await,
            "start_project" => self.tool_start_project().await,
            "stop_project" => self.tool_stop_project().await,
            "prepare_add_service" => self.tool_prepare_add_service(request.arguments).await,
            "get_ai_rules" => self.tool_get_ai_rules(),
            "update_ai_rules" => self.tool_update_ai_rules(request.arguments).await,
            "append_ai_rule" => self.tool_append_ai_rule(request.arguments).await,
            "get_project_knowledge" => self.tool_get_project_knowledge(request.arguments),
            "upsert_project_knowledge" => self.tool_upsert_project_knowledge(request.arguments),
            "verify_project_knowledge" => self.tool_verify_project_knowledge(request.arguments),
            "delete_project_knowledge" => self.tool_delete_project_knowledge(request.arguments),
            _ => return Err(McpError::method_not_found::<CallToolRequestMethod>()),
        };
        log::info!(
            "[mcp] {} 完成（{}ms）{}",
            name,
            started.elapsed().as_millis(),
            match &result {
                Ok(_) => String::new(),
                Err(e) => format!("，失败: {}", e),
            }
        );
        match result {
            // `ok:false`（例如项目批量启动里有服务失败）也要让客户端把它标成错误：
            // 只放在 text 里的话，模型容易读成"完成了"。
            Ok(value) => {
                // MCP 要求 structuredContent 是对象；任何工具误返回数组/标量时兜底包一层
                let value = if value.is_object() {
                    value
                } else {
                    json!({ "result": value })
                };
                let failed = value.get("ok").and_then(Value::as_bool) == Some(false);
                Ok(if failed {
                    CallToolResult::structured_error(value)
                } else {
                    CallToolResult::structured(value)
                }
                .into())
            }
            // 工具级失败：模型必须能读到原因（协议错误会被客户端渲染成"内部错误"）
            Err(e) => Ok(CallToolResult::structured_error(json!({
                "ok": false,
                "error": e,
            }))
            .into()),
        }
    }
}
