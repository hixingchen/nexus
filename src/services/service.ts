import { invoke } from '@tauri-apps/api/core';

export interface ToolCommand {
  id: string;
  name: string;
  command: string;
  /** 执行超时（秒）：不填 = 默认 60；0 = 不限制（长构建类命令）；正数 = 该秒数 */
  timeout_secs?: number;
}

/**
 * 解析 `tool_commands` 这个 TEXT 列（DB → JSON 串 → 结构体数组）。
 *
 * 为什么需要校验而不能直接 `as ToolCommand[]`：DB 里的字符串是**不受信数据**
 * （手改过 DB、旧 schema、写到一半），`JSON.parse` 只保证"是合法 JSON"。
 * 一个 `{"a":1}` 或 `[1,2]` 会产出 `id`/`name`/`command` 全为 undefined 的条目，
 * 右键菜单渲染出无名项，运行它会把 `commandId: undefined` 送进 `run_tool_command`。
 * 这里逐项校验并丢弃非法条目，是全项目唯一真实的"不受信数据跨边界"点。
 */
export function parseToolCommands(raw: string | null | undefined): ToolCommand[] {
  if (!raw) return [];
  // 丢弃必须留痕（CQ-33）：这是全项目唯一真实的"不受信数据跨边界"点，而它此前是
  // 完全静默的——用户在界面上只看到"工具命令右键菜单变空了"，排查方向完全错
  // （会去查服务配置、查工具库，而问题在那一列 JSON 上）。控制台给得出原始片段与条数。
  const warn = (reason: string, extra?: unknown) => {
    console.warn(
      `[nexus] 工具命令配置${reason}，本次按空处理（服务配置本身没有被改动）:`,
      typeof raw === 'string' ? raw.slice(0, 200) : raw,
      extra ?? '',
    );
  };
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (e) {
    warn('不是合法 JSON', e);
    return [];
  }
  if (!Array.isArray(parsed)) {
    warn(`不是数组（实际是 ${typeof parsed}）`);
    return [];
  }
  const kept = parsed.filter((it): it is ToolCommand => {
    if (typeof it !== 'object' || it === null) return false;
    const o = it as Record<string, unknown>;
    return typeof o.id === 'string' && typeof o.name === 'string' && typeof o.command === 'string'
      && (o.timeout_secs === undefined || typeof o.timeout_secs === 'number');
  });
  if (kept.length !== parsed.length) {
    warn(`里有 ${parsed.length - kept.length} 条缺少 id/name/command（已丢弃）`);
  }
  return kept;
}

export interface Service {
  id: string;
  project_id: string;
  name: string;
  command: string;
  cwd: string;
  watch_paths: string;    // JSON array
  watch_include: string;  // glob patterns, one per line
  watch_exclude: string;  // patterns to exclude, one per line
  env_vars: string;       // KEY=VALUE dotenv format
  /** 0=关闭监听, 1=确认重启, 2=自动重启, 3=仅 AI 修改后重启（不挂文件监听） */
  restart_mode: number;
  enabled: boolean;
  show_file_tree: boolean;
  /** 是否显示卡片上的「打开」按钮（默认关；旧后端缺省按 false 处理） */
  open_enabled?: boolean;
  /** 指定打开端口；0 = 自动（唯一监听端口时直接用它） */
  open_port?: number;
  sort_index: number;
  tool_commands: string;  // JSON array of ToolCommand
  /**
   * 重启前构建命令（空串 = 不构建）。只在显式构建动作（「构建并重启」「构建并启动」）
   * 与"改代码后重启"（文件变更自动重启、AI 改代码后重启）执行；
   * 纯重启、启动、开机启动、崩溃恢复都不执行
   */
  build_command?: string;
  /** 构建超时（秒）：0 = 不限制；缺省 600 */
  build_timeout_secs?: number;
  /** 是否由开机启动器在登录前启动（与 enabled「跟随项目启动」独立） */
  boot_enabled: boolean;
  /** 开机启动顺序（独立于展示排序 sort_index） */
  boot_order: number;
  /** 就绪检查 JSON（空串 = 进程存活即继续） */
  boot_check: string;
  /** 未就绪时是否阻断后续开机服务 */
  boot_required: boolean;
  /** 开机启动凭据模式：s4u / password（两个模式各有一套 runner） */
  boot_credential_mode: BootCredentialMode;
  /** 本地服务的就绪检查 JSON（空串/缺省 = 进程存活即就绪；与 boot_check 同形状） */
  health_check?: string;
  /**
   * 未就绪时是否阻断「全部启动」的后续服务（缺省 = true，与开关上线前一致）。
   * 关闭后检查仍用于运行态 ready/unready 与自动重启探测，只是批量启动不再等待。
   */
  health_required?: boolean;
  /**
   * 稳定运行后崩溃是否自动重启（默认开启；本地启动与开机启动的服务共用）。
   *
   * 旧后端/模板没有这个字段时按 true 处理（与开关上线前的行为一致）。
   * 启动失败（运行不足 10 秒）始终不自动重启，与这个开关无关。
   */
  crash_restart?: boolean;
}

export type BootCredentialMode = 's4u' | 'password';

/**
 * 删除服务/项目的结果。
 *
 * 删除本身成功，但停止进程可能失败（安全软件拦截、启动器失联、外部进程不受管等）。
 * 数据库记录删掉后界面上再没有入口，必须把失败原因带回前端提示。
 */
export interface DeleteResult {
  stop_warnings: string[];
}

export interface Project {
  id: string;
  name: string;
  path: string;
  pinned: boolean;
  sort_index: number;
}

/**
 * 组件侧看到的项目详情：**只有 project**（ARCH-29）。
 *
 * `ProjectDetail.services` 是 IPC 的传输通道（后端一次调用把服务列表捎回来，省一次
 * 往返），收到后立刻写进 `useSvcCacheStore`，之后全仓只从那里读。原先"组件别读它"
 * 只靠一句 `@deprecated` 注释约束——把它从组件侧的类型里去掉之后，读它变成编译错误，
 * 而 `svcCacheStore` 的引用计数正建立在"服务的读点只有一个"这个前提上。
 */
export interface ProjectDetailView {
  project: Project;
}

export interface ProjectDetail {
  project: Project;
  /**
   * 服务列表在本载荷里**只是缓存传输通道**：`useProjectDetail` 收到后立刻写进
   * `svcCacheStore`，组件一律从那里取（单一来源）。
   *
   * 为什么不删掉它：删了就得为同一份数据再发一次 IPC。为什么不读它：读了就有了第二份
   * 服务列表，"改一处漏一处"的经典现场（见架构审计 ARCH-18）。标 `@deprecated` 是为了
   * 让编辑器把它划掉——这是当前唯一能机械提醒的手段。
   *
   * @deprecated 请从 `useSvcCacheStore` 取服务列表
   */
  services: Service[];
}

export interface ToolCommandResult {
  success: boolean;
  /** stdout/stderr 按时间序合并的输出（与 cmd 终端展示一致） */
  output: string;
  exit_code: number | null;
}

/** 服务模板：跨项目复用的服务配置 */
export interface ServiceTemplate {
  id: string;
  name: string;
  command: string;
  cwd: string;
  watch_paths: string;
  watch_include: string;
  watch_exclude: string;
  env_vars: string;
  restart_mode: number;
  enabled: boolean;
  show_file_tree: boolean;
  /** 从模板添加服务时一并复制的「打开」配置 */
  open_enabled?: boolean;
  open_port?: number;
  tool_commands: string;
  /** 重启前构建命令（空串 = 不构建）；从模板添加服务时复制 */
  build_command?: string;
  /** 构建超时（秒）：0 = 不限制；缺省 600 */
  build_timeout_secs?: number;
  /** 模板携带的默认打开工具（从模板添加服务时复制为新服务绑定） */
  open_tool_id: string;
  /** 从模板添加服务时复制的崩溃自动重启开关（默认开） */
  crash_restart?: boolean;
  created_at: string;
}

/** 工具命令输出的单行（批量事件的元素） */
export interface ToolCommandLogLine {
  stream: 'stdout' | 'stderr';
  data: string;
}

/**
 * 工具命令实时输出事件（run_id 用于区分并发执行）。
 *
 * 批量而非逐行：后端每 50ms 把攒下的行一次发出（`commands/process.rs`），
 * 否则 5000 行的构建输出就是 5000 次跨线程序列化 + 主线程脚本执行。
 */
export interface ToolCommandLogBatchPayload {
  run_id: string;
  lines: ToolCommandLogLine[];
}

// ─── Project Knowledge API ──────────────────────────────────

/**
 * 项目知识条目：AI 跨会话积累的**项目事实**（依赖/启动/踩坑/约定），
 * 保存在 Nexus 数据库，随项目删除；会话上下文自动注入其目录摘要。
 */
export interface ProjectKnowledgeEntry {
  id: string;
  project_id: string;
  /** dependency | startup | pitfall | convention | note */
  kind: string;
  title: string;
  content: string;
  /** ai = 会话中由 AI 记录；user = 界面手工编辑 */
  source: string;
  created_at: string;
  updated_at: string;
  /**
   * 上次核实时间（UTC `YYYY-MM-DD HH:MM:SS`）；超过 30 天未核实 → 「待核实」。
   * `updated_at` 只在内容变过时动，`verify` 只刷新这个字段。
   */
  last_verified_at: string;
}

/** 知识库导入结果（与后端 `KnowledgeImportResult` 对应） */
export interface KnowledgeImportResult {
  inserted: number;
  updated: number;
  skipped: number;
  errors: string[];
}

export const knowledgeApi = {
  list: (projectId: string, query?: string) =>
    invoke<ProjectKnowledgeEntry[]>('list_project_knowledge', { projectId, query }),
  /** 传 id = 按条目编辑（允许改标题，不会新增）；不传 = 新增（按 kind+title 去重） */
  upsert: (projectId: string, kind: string, title: string, content: string, id?: string) =>
    invoke<ProjectKnowledgeEntry>('upsert_project_knowledge', { projectId, kind, title, content, id }),
  /** 标记「刚核实」：只刷新 last_verified_at（不改内容） */
  verify: (projectId: string, id: string) =>
    invoke<ProjectKnowledgeEntry>('verify_project_knowledge', { projectId, id }),
  /** 预览每轮注入给 AI 的目录摘要（与 /ai/knowledge 同一个 context_digest） */
  previewDigest: (projectId: string) =>
    invoke<string>('preview_project_knowledge_digest', { projectId }),
  remove: (id: string) => invoke<void>('delete_project_knowledge', { id }),
  /** 导出为 zip（path 来自系统保存对话框）；返回导出条数 */
  exportZip: (projectId: string, path: string) =>
    invoke<number>('export_project_knowledge', { projectId, path }),
  /** 从 zip 导入（合并：按 kind+title 更新/新增，不删除现有条目） */
  importZip: (projectId: string, path: string) =>
    invoke<KnowledgeImportResult>('import_project_knowledge', { projectId, path }),
};

// ─── Service API (scoped to project) ────────────────────────

export const serviceApi = {
  /**
   * 给项目添加服务。
   *
   * 后四个字段可选：不传时后端用默认值（监听包含 `*`、排除一套常见目录、启用、
   * 不显示文件树）。服务面板新建时会全部传上——它要把用户一次填的配置直接落库。
   */
  add: (params: {
    projectId: string;
    name: string;
    command: string;
    cwd: string;
    watchPaths: string;
    envVars: string;
    restartMode: number;
    toolCommands: string;
    /** 重启前构建命令（空/不传 = 不构建） */
    buildCommand?: string;
    /** 构建超时（秒）：不传 = 600；0 = 不限制 */
    buildTimeoutSecs?: number;
    watchInclude?: string;
    watchExclude?: string;
    enabled?: boolean;
    showFileTree?: boolean;
    openEnabled?: boolean;
    openPort?: number;
    bootEnabled?: boolean;
    bootOrder?: number;
    bootCheck?: string;
    bootRequired?: boolean;
    bootCredentialMode?: BootCredentialMode;
    /** 本地服务就绪检查 JSON（空串/不传 = 进程存活即就绪） */
    healthCheck?: string;
    /** 未就绪时是否阻断「全部启动」的后续服务；不传 = 阻断 */
    healthRequired?: boolean;
    /** 崩溃后自动重启；不传 = 默认开启 */
    crashRestart?: boolean;
  }) => invoke<Service>('add_service', {
    params: {
      projectId: params.projectId,
      name: params.name,
      command: params.command,
      cwd: params.cwd,
      watchPaths: params.watchPaths,
      envVars: params.envVars,
      restartMode: params.restartMode,
      toolCommands: params.toolCommands,
      buildCommand: params.buildCommand,
      buildTimeoutSecs: params.buildTimeoutSecs,
      watchInclude: params.watchInclude,
      watchExclude: params.watchExclude,
      enabled: params.enabled,
      showFileTree: params.showFileTree,
      openEnabled: params.openEnabled,
      openPort: params.openPort,
      bootEnabled: params.bootEnabled,
      bootOrder: params.bootOrder,
      bootCheck: params.bootCheck,
      bootRequired: params.bootRequired,
      bootCredentialMode: params.bootCredentialMode,
      healthCheck: params.healthCheck,
      healthRequired: params.healthRequired,
      crashRestart: params.crashRestart,
    }
  }),

  /**
   * 更新服务配置。
   *
   * 返回的不只是成败：**保存成功但文件监听没跟上**是可能发生的（CQ-35），
   * 那时若只回一个 Ok，界面会照着"已保存"提示，而用户改文件毫无反应——
   * 与 `file_watcher.rs` 专门把同类失败从 `Ok(())` 改成 `Err` 要消灭的症状同一个。
   */
  update: (params: {
    id: string;
    name: string;
    command: string;
    cwd: string;
    watchPaths: string;
    watchInclude: string;
    watchExclude: string;
    envVars: string;
    restartMode: number;
    enabled: boolean;
    showFileTree: boolean;
    openEnabled: boolean;
    openPort: number;
    toolCommands: string;
    /** 重启前构建命令；不传 = 保持原值，空串 = 不构建 */
    buildCommand?: string;
    /** 构建超时（秒）；不传 = 保持原值 */
    buildTimeoutSecs?: number;
    bootEnabled: boolean;
    bootOrder: number;
    bootCheck: string;
    bootRequired: boolean;
    bootCredentialMode: BootCredentialMode;
    /** 本地服务就绪检查 JSON（空串 = 进程存活即就绪） */
    healthCheck: string;
    /** 未就绪时是否阻断「全部启动」的后续服务；不传 = 保持原值 */
    healthRequired?: boolean;
    /** 崩溃后自动重启；不传 = 保持原值 */
    crashRestart?: boolean;
  }) => invoke<{ watch_refreshed: boolean; watch_error: string; boot_manifest_error: string }>('update_service', {
    params: {
      id: params.id,
      name: params.name,
      command: params.command,
      cwd: params.cwd,
      watchPaths: params.watchPaths,
      watchInclude: params.watchInclude,
      watchExclude: params.watchExclude,
      envVars: params.envVars,
      restartMode: params.restartMode,
      enabled: params.enabled,
      showFileTree: params.showFileTree,
      openEnabled: params.openEnabled,
      openPort: params.openPort,
      toolCommands: params.toolCommands,
      buildCommand: params.buildCommand,
      buildTimeoutSecs: params.buildTimeoutSecs,
      bootEnabled: params.bootEnabled,
      bootOrder: params.bootOrder,
      bootCheck: params.bootCheck,
      bootRequired: params.bootRequired,
      bootCredentialMode: params.bootCredentialMode,
      healthCheck: params.healthCheck,
      healthRequired: params.healthRequired,
      crashRestart: params.crashRestart,
    }
  }),

  /** 删除服务（会先停止运行中的实例；stop_warnings 非空 = 有进程没停掉） */
  delete: (id: string) => invoke<DeleteResult>('delete_service', { id }),

  /** 重排项目服务顺序（orderedIds 为新的展示顺序） */
  reorderServices: (projectId: string, orderedIds: string[]) =>
    invoke<void>('reorder_services', { projectId, orderedIds }),

  // ── 服务模板（跨项目复用） ──
  getServiceTemplates: () => invoke<ServiceTemplate[]>('get_service_templates'),
  /** 重排服务模板顺序 */
  reorderServiceTemplates: (orderedIds: string[]) =>
    invoke<void>('reorder_service_templates', { orderedIds }),
  saveServiceAsTemplate: (serviceId: string) =>
    invoke<ServiceTemplate>('save_service_as_template', { serviceId }),
  addServiceFromTemplate: (projectId: string, templateId: string) =>
    invoke<Service>('add_service_from_template', { projectId, templateId }),

  /** 更新模板配置（编辑模板本身） */
  updateTemplate: (params: {
    id: string;
    name: string;
    command: string;
    cwd: string;
    watchPaths: string;
    watchInclude: string;
    watchExclude: string;
    envVars: string;
    restartMode: number;
    enabled: boolean;
    showFileTree: boolean;
    openEnabled: boolean;
    openPort: number;
    toolCommands: string;
    openToolId: string;
    /** 重启前构建命令；不传 = 保持原值 */
    buildCommand?: string;
    /** 构建超时（秒）；不传 = 保持原值 */
    buildTimeoutSecs?: number;
    /** 崩溃后自动重启；不传 = 保持原值 */
    crashRestart?: boolean;
  }) => invoke<void>('update_service_template', {
    params: {
      id: params.id,
      name: params.name,
      command: params.command,
      cwd: params.cwd,
      watchPaths: params.watchPaths,
      watchInclude: params.watchInclude,
      watchExclude: params.watchExclude,
      envVars: params.envVars,
      restartMode: params.restartMode,
      enabled: params.enabled,
      showFileTree: params.showFileTree,
      openEnabled: params.openEnabled,
      openPort: params.openPort,
      toolCommands: params.toolCommands,
      openToolId: params.openToolId,
      buildCommand: params.buildCommand,
      buildTimeoutSecs: params.buildTimeoutSecs,
      crashRestart: params.crashRestart,
    }
  }),

  deleteServiceTemplate: (id: string) =>
    invoke<void>('delete_service_template', { id }),

  /** 在模板库里直接新建模板（不必先有服务再"另存为模板"），返回带 id 的新模板 */
  createServiceTemplate: (params: {
    name: string;
    command: string;
    cwd: string;
    watchPaths: string;
    watchInclude: string;
    watchExclude: string;
    envVars: string;
    restartMode: number;
    enabled: boolean;
    showFileTree: boolean;
    openEnabled: boolean;
    openPort: number;
    toolCommands: string;
    openToolId: string;
    /** 重启前构建命令；不传 = 不构建 */
    buildCommand?: string;
    /** 构建超时（秒）；不传 = 600 */
    buildTimeoutSecs?: number;
    /** 崩溃后自动重启；不传 = 默认开启 */
    crashRestart?: boolean;
  }) => invoke<ServiceTemplate>('create_service_template', { params }),

  /** 导出模板到 JSON 文件（ids 为空 = 全部），返回导出的模板数 */
  exportServiceTemplates: (path: string, ids: string[] = []) =>
    invoke<number>('export_service_templates', { path, ids }),

  /** 从 JSON 文件导入模板（重名自动改名，工具按名字匹配本机工具库） */
  importServiceTemplates: (path: string) =>
    invoke<ImportTemplatesResult>('import_service_templates', { path }),
};

/**
 * 模板导入的结果。
 *
 * 字段名与后端 `ImportTemplatesResult` **逐字对应**（响应 DTO 一律 snake_case，
 * 见 src-tauri/src/contract.rs 顶部的规则与它的契约测试）
 */
export interface ImportTemplatesResult {
  imported: number;
  /** 与库里已有模板同名的数量（只统计，**不改名**——库里本来就允许同名） */
  duplicated: number;
  /** 本机工具库里没有、因而没绑上的工具名 */
  missing_tools: string[];
  /** 工作目录在本机不存在的模板名（导入不因此失败，但用户需要知道） */
  missing_dirs: string[];
}

// ─── Project API ────────────────────────────────────────────

export const projectApi = {
  /** 获取所有项目（列表用，不含服务） */
  getAll: () => invoke<Project[]>('get_projects'),

  /** 获取项目详情（含服务列表） */
  getDetail: (projectId: string) =>
    invoke<ProjectDetail>('get_project_detail', { projectId }),

  /** 创建项目 */
  add: (name: string, path: string) =>
    invoke<Project>('add_project', { name, path }),

  /** 更新项目 */
  update: (id: string, name: string, path: string) =>
    invoke<void>('update_project', { id, name, path }),

  /** 删除项目（会先停止项目下运行中的实例；stop_warnings 非空 = 有进程没停掉） */
  delete: (id: string) => invoke<DeleteResult>('delete_project', { id }),

  /** 复制项目（含所有服务配置） */
  duplicate: (id: string) => invoke<Project>('duplicate_project', { id }),

  /** 切换项目收藏（字段名仍是 pinned） */
  togglePin: (id: string) => invoke<boolean>('toggle_pin_project', { id }),
};

// ─── Process API ────────────────────────────────────────────

/** 运行中的服务（含所属项目，供项目级运行状态判断） */
export interface RunningService {
  service_id: string;
  project_id: string;
  /**
   * 正在跟随的日志文件（null/缺省 = 没在跟随）。
   *
   * 服务用 `start` 另开窗口跑时（Tomcat 的 startup.bat），stdout 拿不到内容，
   * 面板读的是它自己写的日志文件——这里告诉前端跟的是哪个文件，菜单据此提供"取消跟随"。
   */
  followed_log?: string | null;
  /** 进程来源：local = Nexus 自己拉起，boot = 开机启动器（旧后端缺省时按 local 处理） */
  source?: 'local' | 'boot';
  /** 就绪阶段：starting = 等待检查，ready = 检查通过，unready = 检查超时（进程仍在跑） */
  phase?: 'starting' | 'ready' | 'unready';
  /** 配置了就绪检查时的说明（如 `TCP 127.0.0.1:3306`）；null/缺省 = 未配置 */
  health_note?: string | null;
  /** 自动发现的监听端口（去重升序；一个服务可能有多个） */
  listening_ports?: number[];
}

/** 占用端口的进程（端口冲突提示用） */
export interface PortOccupant {
  pid: number;
  name: string;
  /** 可执行文件完整路径；无权限/已退出时为 null（此时不能「打开占用者目录」） */
  path: string | null;
  /** 是否是 Nexus 自己：界面禁止对自己的进程执行「结束」 */
  is_self: boolean;
}

/** 一个端口冲突：端口 + 当前占用它的进程 */
export interface PortConflict {
  port: number;
  occupants: PortOccupant[];
}

/** 意外退出的服务（崩溃/秒退/spawn 失败）；主动停止不算失败 */
export interface FailedService {
  service_id: string;
  /** 服务显示名（系统通知/失败卡片直接用它，前端不必再查缓存；旧后端缺省） */
  service_name?: string;
  /** spawn 失败（进程未启动）时为 null */
  exit_code: number | null;
  timestamp: string;
  /** 失败来源：local = Nexus 自己拉起，boot = 开机启动器（旧后端缺省时按 local 处理） */
  source?: 'local' | 'boot';
  /** 日志里识别出的端口冲突（EADDRINUSE 等）；缺省 = 不是端口问题 */
  port_conflict?: PortConflict;
  /**
   * 本次运行存活了多久（毫秒）；spawn 失败/启动时刻不可知时缺省。
   *
   * 后端用它区分"启动失败"（<10 秒，不自动重启）与"稳定运行后崩溃"（自动重启）。
   * 前端目前只做透传，展示上不依赖它。
   */
  uptime_ms?: number;
  /** 失败发生时该服务是否开启了崩溃自动重启（服务设置里的开关快照） */
  crash_restart?: boolean;
}

/**
 * 崩溃自动重启事件（后端 `service-auto-restart`）。
 *
 * 只在"预算用尽"或"这次自动重启本身没成功"时发：成功的自动重启是静默的，
 * 崩溃循环里每次弹一条提示会淹没界面。
 */
export interface AutoRestartNotice {
  service_id: string;
  service_name: string;
  /** gave_up = 自动重启次数用尽；failed = 本次自动重启失败 */
  status: 'gave_up' | 'failed';
  attempts: number;
  /** 失败原因（已写进该服务的日志，这里供提示展示） */
  error: string;
}

/**
 * 「AI 改动后重启」的就绪自检结果（后端 `ai-edit-selfcheck`）。
 *
 * 回合结束钩子发起重启后，后端会继续等服务落定（ready/unready/failed），
 * 再把结论推给界面；同一份结论也会写进下一轮 AI 上下文。
 */
export interface AiEditSelfCheckNotice {
  /** 全部服务都已就绪才为 true；unready/超时按"未确认"处理 */
  ok: boolean;
  level: 'success' | 'warning' | 'error';
  title: string;
  /** 一句话结论（不包含错误摘录全文：摘录只在日志面板与下一轮上下文里） */
  detail: string;
}

/** 运行状态总览：运行中 + 意外失败 */
interface ProcessStatus {
  running: RunningService[];
  failed: FailedService[];
}

/** 单服务启动工作流的结果（后端 start_service_workflow） */
export interface StartServiceOutcome {
  started: boolean;
  port_conflict: PortConflict | null;
  watch_error: string | null;
  other_enabled_not_running: string[];
}

/** 项目批量启动工作流的结果（后端 start_project_workflow） */
export interface StartProjectOutcome {
  errors: string[];
  cancelled: boolean;
  watch_error: string | null;
}

export const processApi = {
  /**
   * 启动单个服务（统一工作流：启动 → 成功后挂该服务文件监听；`prechecked=true` 跳过预检）。
   *
   * 端口冲突弹框由调用方先做（checkStartConflict → 用户确认）；确认后传 prechecked=true。
   */
  start: (serviceId: string) =>
    invoke<StartServiceOutcome>('start_service_workflow', { serviceId, prechecked: true }),

  /** 停止单个服务（统一工作流：停进程 → 移除该服务文件监听） */
  stop: (serviceId: string) =>
    invoke<void>('stop_service_workflow', { serviceId }),

  /**
   * 重启单个服务。
   *
   * **纯重启**：停止 + 启动，不执行构建（构建是显式动作，见 buildAndRestart）。
   * 统一工作流：成功后补挂该服务文件监听（返回 watch_error）。
   */
  restart: (serviceId: string) =>
    invoke<string | null>('restart_service_workflow', { serviceId }),

  /**
   * 构建并重启：先停止服务 → 构建（输出进服务日志）→ 成功才启动；运行中/未运行都可用。
   * 构建失败时服务保持停止，错误文本里带输出尾部。
   * 模式 1/2 的文件变更重启走这里（"让新代码生效"的重启必须重建产物）。
   * 统一工作流：成功后补挂该服务文件监听（返回 watch_error）。
   */
  buildAndRestart: (serviceId: string) =>
    invoke<string | null>('build_restart_service_workflow', { serviceId }),

  /** 构建并启动（仅未运行且配置了构建命令的服务）：先构建，成功才启动；成功挂监听 */
  buildAndStart: (serviceId: string) =>
    invoke<string | null>('build_start_service_workflow', { serviceId }),

  /**
   * 启动前端口冲突预检：配置了 open_port 用它，否则用上次实际监听的端口。
   * null = 无冲突；返回 Some 时界面展示占用进程并让用户选择处置方式。
   */
  checkStartConflict: (serviceId: string) =>
    invoke<PortConflict | null>('check_service_start_conflict', { serviceId }),

  /**
   * 结束占用端口的进程（后端会复核 PID 此刻仍在监听该端口，防 PID 复用误杀）。
   * 只应在用户确认后调用。
   */
  killPortOccupant: (port: number, pid: number) =>
    invoke<void>('kill_port_occupant', { port, pid }),

  /** 在资源管理器中定位占用者（路径由后端按 PID 解析，避免前端传任意路径绕过白名单） */
  openPortOccupant: (port: number, pid: number) =>
    invoke<void>('open_port_occupant', { port, pid }),

  /** 一键启动项目所有已启用服务（统一工作流：含项目级文件监听）；cancelled = 被「全部停止」中断 */
  startProject: (projectId: string) =>
    invoke<StartProjectOutcome>('start_project_workflow', { projectId }),

  /** 停止项目所有服务（同时取消进行中的「全部启动」）；返回逐个服务的失败清单（空 = 全部成功） */
  stopProject: (projectId: string) =>
    invoke<string[]>('stop_project_services', { projectId }),

  /** 获取运行状态总览（运行中 + 意外失败） */
  getRunning: () => invoke<ProcessStatus>('get_running'),

  /** 取消跟随日志文件（服务本身不受影响）；返回被取消的文件路径 */
  unfollowLog: (serviceId: string) =>
    invoke<string | null>('unfollow_service_log', { serviceId }),

  /** 执行工具命令 */
  runToolCommand: (serviceId: string, commandId: string, runId: string) =>
    invoke<ToolCommandResult>('run_tool_command', { serviceId, commandId, runId }),

  /** 停止正在执行的工具命令（按 run_id 终止其进程树） */
  stopToolCommand: (runId: string) => invoke<void>('stop_tool_command', { runId }),
};

// ─── Watcher API ───────────────────────────────────────────

export interface FileChange {
  path: string;
  service_name: string;
  service_id: string;
  kind: string;
  /** 0=关闭监听, 1=确认重启, 2=自动重启；3 不会出现在文件变更事件里（不挂监听） */
  restart_mode: number;
}

export interface FileChangeEvent {
  project_id: string;
  project_name: string;
  changes: FileChange[];
}

// ─── Layout API ────────────────────────────────────────────

export const layoutApi = {
  save: (items: Record<string, string>) =>
    invoke<void>('save_layout', { items }),

  load: () => invoke<Record<string, string>>('load_layout'),

  /**
   * 恢复默认布局：删掉布局表里除「当前选中的项目」以外的全部键，返回删除的行数。
   *
   * 为什么是"删行"而不是"写一份默认值回去"：默认值是各组件的字面量
   * （`MainLayout` 的 `useState(260)` 等），后端并不知道它们——见
   * `commands/layout.rs::reset_layout` 的说明。
   */
  reset: () => invoke<number>('reset_layout'),
};

// ─── Security API ──────────────────────────────────────────

export const securityApi = {
  setProjectRoot: (root: string | null) =>
    invoke<void>('set_project_root', { path: root }),
};

// ─── Watcher API ───────────────────────────────────────────

export const watchApi = {
  /** 启动文件监听：serviceId 为空=项目级（所有 1/2 模式的服务），非空=单服务追加 */
  start: (projectId: string, serviceId?: string) =>
    invoke<void>('start_watching', { projectId, serviceId: serviceId ?? null }),

  /** 停止文件监听：serviceId 为空=项目级（全部停止），非空=仅移除该服务 */
  stop: (projectId: string, serviceId?: string) =>
    invoke<void>('stop_watching', { projectId, serviceId: serviceId ?? null }),
};

// ─── 外部打开工具 API（服务右键「用 XX 打开」）────────────

/**
 * 外部打开工具（服务右键「用 XX 打开」）
 * executable：程序路径（.exe 直启；.cmd/.bat 自动走 cmd）
 * args：参数模板，{path} 以独立参数注入（不经过 shell，路径含空格无需引号）
 * command：旧版整串命令（遗留字段，executable 为空的历史行使用）
 */
export interface OpenTool {
  id: string;
  name: string;
  command: string;
  executable: string;
  args: string;
}

/** 一键识别本机工具的结果（字段与后端 `DetectedToolsResult` 同名） */
export interface DetectedToolsResult {
  added: OpenTool[];
  /** 探测到但已存在（同名或同路径）而跳过的数量 */
  skipped: number;
}

export const openToolsApi = {
  /** 全部工具（全局共享，按添加顺序） */
  list: () => invoke<OpenTool[]>('list_open_tools'),

  /**
   * 扫描本机已安装的编辑器/IDE/终端，自动添加工具库里还没有的项。
   * `scanDir` 非空时额外扫描该目录（便携版/自定义安装目录，如 HBuilderX）。
   */
  detectAndAdd: (scanDir?: string | null) =>
    invoke<DetectedToolsResult>('detect_and_add_open_tools', { scanDir: scanDir ?? null }),

  /** 新增（id 空）或更新工具 */
  save: (tool: { id?: string | null; name: string; executable: string; args: string }) =>
    invoke<OpenTool>('save_open_tool', { params: tool }),

  /**
   * 删除工具（服务绑定级联解除、模板上的默认引用一并清空）。
   *
   * 删除前先调 usage —— 这一步的代价只有一次查询，换来的是确认框能说清
   * "会影响哪些服务"（UX-4：删除入口是个 11px 图标，而后果跨项目）
   */
  delete: (id: string) => invoke<void>('delete_open_tool', { id }),

  /** 工具被谁引用（删除确认框用）：跨项目的「项目名 / 服务名」+ 模板名 */
  usage: (id: string) => invoke<{ services: string[]; templates: string[] }>('get_open_tool_usage', { id }),

  /** 绑定/解绑服务与工具（toolId 为 null → 解绑） */
  bindService: (serviceId: string, toolId: string | null) =>
    invoke<void>('set_service_open_tool', { serviceId, toolId }),

  /** 项目下所有服务的工具绑定 */
  listBindings: (projectId: string) =>
    invoke<{ service_id: string; tool_id: string }[]>('list_service_open_tool_bindings', { projectId }),

  /** 用服务绑定的工具打开其工作目录 */
  openWith: (serviceId: string) =>
    invoke<void>('open_service_with_tool', { serviceId }),
};

// ─── Node 运行时（nvm-windows）─────────────────────────────

/**
 * 本机 Node 运行时状态。
 *
 * 字段名与后端 `NodeRuntimeStatus` 逐字对应（响应 DTO 一律 snake_case，
 * 见 src-tauri/src/contract.rs 的规则与它的契约测试）。
 */
export interface NodeRuntimeStatus {
  /** 没检测到 nvm-windows 时为 false——界面据此显示引导，而不是当成"一个版本都没装" */
  available: boolean;
  /** 版本存放目录 */
  root: string;
  /** 已安装的版本（新 → 旧） */
  installed: string[];
  /** 当前生效的版本（读 NVM_SYMLINK 软链）；空 = 未设置 */
  current: string;
  /** 不可用时的原因原文 */
  reason: string;
}

/** 索引里的一个可安装版本 */
export interface NodeVersionInfo {
  /** 形如 `v22.23.2`（带 v 前缀，与已安装目录名是同一种写法） */
  version: string;
  /** LTS 代号（如 `Jod`）；不是 LTS 时为空串 */
  lts: string;
}

/**
 * 可安装的版本索引（整份 `index.json`，界面本地筛）。
 *
 * 版本多（800+），所以**一次全拿回来**、搜索在本地做：筛选是即时的，不会每敲一个字发一次请求。
 */
export interface NodeVersionIndex {
  /** 新 → 旧 */
  versions: NodeVersionInfo[];
  /** 实际取索引的地址（面板上要能说清"从哪取的"） */
  index_url: string;
}

/** 一条 nvm 命令的结果：**看 ok（退出码）判断成败**，output 是原文，失败时直接展示 */
export interface NvmCommandResult {
  ok: boolean;
  output: string;
}

/** 安装器跑完的结果（退出码 0 = 走完了向导） */
export interface NvmInstallResult {
  ok: boolean;
  code: number | null;
  /** 安装器在本机的位置 */
  path: string;
}

export const nodeApi = {
  getRuntime: () => invoke<NodeRuntimeStatus>('get_node_runtime'),
  /** 拉可安装版本索引（`<node_mirror>index.json`，要联网，几百 KB） */
  listVersions: () => invoke<NodeVersionIndex>('list_node_versions'),
  install: (version: string) => invoke<NvmCommandResult>('install_node_version', { version }),
  uninstall: (version: string) => invoke<NvmCommandResult>('uninstall_node_version', { version }),
  use: (version: string) => invoke<NvmCommandResult>('use_node_version', { version }),
  /** 配镜像（写 nvm 自己的 settings.txt）：nvm 默认去 nodejs.org 取索引，国内常失败 */
  setMirrors: (nodeMirror: string, npmMirror: string) =>
    invoke<NvmCommandResult>('set_nvm_mirrors', { nodeMirror, npmMirror }),
  /** 下载 nvm-windows 官方安装器到本机（已下过就复用），返回它的路径 */
  downloadNvmInstaller: () => invoke<string>('download_nvm_installer'),
  /** 运行已下载的安装器并等它结束（会弹 UAC 与官方向导） */
  runNvmInstaller: () => invoke<NvmInstallResult>('run_nvm_installer'),
};
