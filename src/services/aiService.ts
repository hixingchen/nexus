import { invoke } from '@tauri-apps/api/core';

/**
 * 私有运行时的探活结果（字段与后端 `DshProbe` 同名）。
 *
 * 把"没装"（`ready: false`）与"装了但跑不起来"（`ready: true` + `problem`）分开——
 * 这是本轮事故的直接教训：原来只回一个 bool，界面只能笼统说"未检测到 dsh，请先安装"，
 * 用户照着重装一遍还是不行，因为真正的原因是"当前 Node 跑不动 dsh"。
 */
interface DshProbe {
  ready: boolean;
  /** 当前生效的那对路径来自哪里（null = 未就绪） */
  source: RuntimeSource | null;
  /** 自带 Node 的版本（如 `v24.21.0`） */
  node_version: string | null;
  /** 实测到的 dsh 版本（跑得起来时才有；后端字段名是 `version`） */
  version?: string | null;
  /** 跑不起来时的原因（人话 + 原话） */
  problem: string | null;
}

/**
 * AI 改完数据后的界面刷新通知（后端 `nexus-data-changed` 事件载荷）。
 *
 * AI 走的是后端命令，不会经过前端的 load/缓存写入；没有这个事件，服务卡片、
 * 项目列表要等用户切项目（组件重挂载）才更新。
 */
export interface NexusDataChanged {
  kind: 'services' | 'templates' | 'projects' | 'tools' | 'boot' | 'node' | 'autostart' | 'layout';
  /** 服务类变更所属项目；全局域为 null */
  project_id: string | null;
  /** 具体变更的服务 id（界面用于判断"是不是正在编辑的那个"） */
  changed_ids: string[];
}

/**
 * AI 预填「添加服务」的草稿（后端 `mcp-open-service-draft` 事件载荷）。
 * 只打开面板，不写库——用户点「保存」才真正创建。
 */
export interface ServiceDraftPayload {
  project_id: string;
  name: string;
  command: string;
  cwd: string;
  watch_paths: string;
  watch_include: string;
  watch_exclude: string;
  env_vars: string;
  /** AI 按服务判断后下发（代码服务 3，中间件/基础设施 0）；面板里可改 */
  restart_mode: number;
  /** AI 按服务判断：源码型服务为 true，中间件/基础设施/脚本为 false */
  show_file_tree: boolean;
  /** AI 按服务判断：只有浏览器可访问的前端/门户才为 true */
  open_enabled: boolean;
  /** 浏览器打开端口；0 = 自动 */
  open_port: number;
  /** 重启前构建命令（空/缺省 = 不构建） */
  build_command?: string;
  /** 构建超时（秒）：0 = 不限制；缺省 600 */
  build_timeout_secs?: number;
}

/** 会话状态快照（字段与后端 AiStatus 同名：响应 DTO 一律 snake_case） */
interface AiStatus {
  running: boolean;
  /** 子 WebView 导航目标（后端已把 host 规范为 localhost；打包环境不受父页 CSP/cookie 同站限制） */
  url: string | null;
  pid: number | null;
  /** 会话工作目录 */
  cwd: string | null;
  runtime: DshProbe;
  /** MCP 工具服务（AI 操作能力）；enabled=false 时 error 给出原因 */
  mcp: { enabled: boolean; error: string | null };
}

/** 在跑的 AI 会话摘要（`ai_sessions`；「切换 AI 会话」列表用） */
export interface AiRunningSession {
  cwd: string | null;
}

/** 这一对路径是哪来的（与后端 `RuntimeSource` 的 serde 表示一致） */
export type RuntimeSource = 'manual' | 'private';

/** AI 运行时状态（设置 > AI 运行时；字段与后端 AiRuntimeStatus 同名） */
export interface AiRuntimeStatus {
  ready: boolean;
  /** 当前生效的那对路径来自哪里（null = 未就绪） */
  source: RuntimeSource | null;
  node_version: string | null;
  dsh_version: string | null;
  problem: string | null;
  /** 占用磁盘字节数（"卸载能腾出多少"） */
  size_bytes: number;
  /** 当前生效的那对路径（手动指定时是用户填的那些） */
  path: string;
  /** 自动装的那份的安装目录——**"卸载"删的始终是这一个** */
  install_dir: string;
  /** 是否设了手动指定（界面据此显示「清除」入口） */
  has_manual: boolean;
  /** 安装步骤名（后端 `STEPS` 的唯一事实来源，界面不自己维护一份） */
  steps: string[];
}

/** 安装进度（`ai-runtime-progress` 事件载荷） */
export interface RuntimeProgress {
  /** 当前步骤下标（`steps` 的下标） */
  step_index: number;
  /** 这一步里的子状态（如 "12.3 MB / 35.9 MB"） */
  detail: string;
  downloaded: number;
  total: number;
}

/** 运行时安装进度事件名（与 `commands/ai.rs` 的 `app.emit` 一致） */
export const AI_RUNTIME_PROGRESS_EVENT = 'ai-runtime-progress';

/** 导出 / 导入进度（`ai-runtime-transfer-progress` 事件载荷） */
export interface RuntimeTransferProgress {
  /** 这次是导出还是导入（决定界面文案） */
  kind: 'export' | 'import';
  /** 阶段名（"打包" / "解压" / "验证" / "替换"） */
  phase: string;
  /** 阶段内的细节（当前文件 / 字节数） */
  detail: string;
  /** 已处理字节 */
  done: number;
  /** 预期字节（0 = 未知） */
  total: number;
}

/** 运行时打包 / 导入进度事件名（与 `commands/ai.rs` 的常量一致） */
export const AI_RUNTIME_TRANSFER_PROGRESS_EVENT = 'ai-runtime-transfer-progress';

/** 导出结果（`ai_runtime_export` 返回值） */
export interface RuntimeExportResult {
  path: string;
  bytes: number;
  entries: number;
  node_version: string;
  dsh_version: string;
}

/** 创建 AI 面板子 WebView 的入参（矩形以内容区 DOM 槽为准） */
interface PanelWebviewBounds {
  windowLabel: string;
  label: string;
  url: string;
  x: number;
  y: number;
  width: number;
  height: number;
  /**
   * 当前项目目录：后端据此找出该项目最新的会话，在 dsh 页面脚本运行前预置
   * "上次会话"记忆（新 origin 的第一次打开也能直接恢复，而不是新建空白会话）。
   */
  projectCwd: string | null;
  /**
   * false（默认）= 每次打开新建会话：清掉 dsh 的"当前会话"记忆；
   * true = 恢复上次使用的会话。
   */
  resumeSession: boolean;
}

/** 规则版本概要（「本轮注入」查看入口用；只读） */
export interface AiRulePreview {
  content_chars: number;
  updated_at: string;
  last_synced_at: string;
  /** 空串 = 最近一次同步成功；否则是失败原因 */
  last_sync_error: string;
  /** 最新一条规则历史快照的 id（当前版本）；无历史为 null */
  version_id: number | null;
  version_created_at: string;
}

/** 「本轮注入」查看入口：与 /ai/knowledge 同源的注入全文 + 规则版本 */
export interface AiInjectionPreview {
  project_id: string;
  project_name: string;
  /** 运行现场摘要（现场重建） */
  scene: string;
  /** 上一轮改动后的自检结果（无会话/无自检时为空串） */
  self_check: string;
  /** 项目知识目录（context_digest） */
  knowledge: string;
  /** 三块拼好的全文（= dsh 每轮拿到的文本） */
  text: string;
  total_chars: number;
  rules: AiRulePreview;
}

export const aiService = {
  /** 查询某个项目的会话状态（cwd 省略 = 任一在跑会话的快照，兼容旧调用） */
  status: (cwd?: string | null) => invoke<AiStatus>('ai_status', { cwd: cwd ?? null }),
  /**
   * 启动（或按需重启）dsh web 会话。
   * cwd：工作目录；name：项目显示名（dsh workspace 标题用，保证 GUI
   * 工作区名与 Nexus 项目列表一致）
   */
  start: (cwd: string | null, name: string | null = null) =>
    invoke<AiStatus>('ai_start', { cwd, name }),
    /** 停止某个项目的会话（只停该 cwd；多项目会话池里别的项目继续跑；cwd 省略 = 停全部） */
    stop: (cwd?: string | null) => invoke<void>('ai_stop', { cwd: cwd ?? null }),
    /** 列出当前在跑会话的 cwd（切换列表用；前端重载后仍能发现后台会话） */
    sessions: () => invoke<AiRunningSession[]>('ai_sessions'),
    /** 「本轮注入」查看：当前项目下一轮注入给 AI 的全文 + 规则版本概要 */
  getInjectionPreview: (projectId: string) =>
    invoke<AiInjectionPreview>('get_ai_injection_preview', { projectId }),
  /** 查询 dsh 当前版本与 npm 最新版（联网） */
  checkUpdate: () => invoke<DshVersionInfo>('ai_check_update'),
  /** 升级/安装 dsh 到最新版；返回升级后的当前版本号（可能为空串） */
  upgrade: () => invoke<string>('ai_upgrade_dsh'),
  /**
   * 创建面板子 WebView。必须经 Rust 命令而非 JS `new Webview()`：
   * 只有命令入口能带 initialization_script（dsh 页面焦点记忆/恢复脚本），
   * 原因与实现见 src-tauri/src/commands/ai.rs。
   */
  createPanelWebview: (bounds: PanelWebviewBounds) =>
    invoke<void>('create_ai_panel_webview', { ...bounds }),
  /**
   * 把系统焦点交给面板子 WebView（切回窗口时用）。
   * 走 Rust 的 SetFocus：wry 的 set_focus 底层是 MoveFocus，语义不同会破坏输入。
   */
  focusPanel: (windowLabel: string, label: string) =>
    invoke<void>('ai_panel_focus', { windowLabel, label }),

  /**
   * 提交 AI（MCP）高危操作的确认结果。只有用户点「允许一次」才传 approved=true；
   * 关闭弹窗（✕ / Esc / 遮罩）按拒绝处理。
   */
  confirmMcpAction: (id: number, approved: boolean) =>
    invoke<void>('mcp_confirm_response', { id, approved }),

  // ─── 私有运行时（设置 > AI 运行时） ───────────────────────
  /** 运行时状态：版本、路径、占用空间、跑不起来时的原因 */
  runtimeStatus: () => invoke<AiRuntimeStatus>('ai_runtime_status'),
  /**
   * 安装 / 重新安装运行时（下载 Node + 装 dsh，首次约 300MB）。
   * 后端会**先停掉 AI 会话**（私有 node.exe 被占用就删不掉旧目录）。
   * 进度经 `ai-runtime-progress` 事件推送；失败时 reject 的是 `RuntimeFailure` 对象。
   */
  runtimeInstall: () => invoke<AiRuntimeStatus>('ai_runtime_install'),
  /** 卸载运行时（删 `~/.nexus/runtime`，约 300MB）。**不碰 `~/.dsh`**（登录凭据与全部会话） */
  runtimeUninstall: () => invoke<void>('ai_runtime_uninstall'),
  /**
   * **手动指定**运行时（A 方案）：填 `node.exe` 与 dsh 的路径，绕开那 300MB 下载。
   * 给内网机器、或机器上本来就有可用 Node + dsh 的情况。
   * 后端保存前会**当场实测一次**并先停掉会话，失败时会 reject 一个人话原因。
   */
  runtimeSetManual: (nodeExe: string, dshPath: string) =>
    invoke<AiRuntimeStatus>('ai_runtime_set_manual', { nodeExe, dshPath }),
  /** 清除手动指定，回到用 Nexus 自带的那份 */
  runtimeClearManual: () => invoke<AiRuntimeStatus>('ai_runtime_clear_manual'),
  /**
   * 导出自带的 AI 运行时为 zip（内网 / 下载不通时搬到目标机）。
   * 只支持 `source === 'private'` 且实测可跑的那份。
   */
  runtimeExport: (path: string) => invoke<RuntimeExportResult>('ai_runtime_export', { path }),
  /**
   * 从 zip 导入并替换 Nexus 自带的运行时。
   * 后端会先停 AI 会话；解压/验证失败不动现有运行时；成功后清除会遮住它的手动指定。
   */
  runtimeImport: (path: string) => invoke<AiRuntimeStatus>('ai_runtime_import', { path }),
};

// ─── 错误结构化 ────────────────────────────────────────────────

/** 后端错误码前缀（与 `src-tauri/src/commands/ai.rs` 的同名常量一一对应） */
const ERR_RUNTIME_MISSING = 'ai_runtime_missing';
const ERR_RUNTIME_BROKEN = 'ai_runtime_broken';

export type AiErrorKind =
  /** 运行时还没准备（给「准备运行时」按钮） */
  | 'runtime_missing'
  /** 装了但跑不起来（给「重新安装」按钮 + 原话） */
  | 'runtime_broken'
  | 'other';

/**
 * 结构化后的 AI 错误。
 *
 * 为什么不在界面里直接判 `msg.includes(...)`：那种写法把"文案"当成了协议——后端改一个字，
 * 界面就静默走错分支。这里改成解析**错误码**，文案怎么改都不影响该给哪个按钮。
 */
export interface AiError {
  kind: AiErrorKind;
  /** 卡在哪一步（后端给的步骤名）；与具体步骤无关时为 null */
  step: string | null;
  /** 人话摘要（卡片正文那句） */
  summary: string;
  /** 原始输出（npm / node / curl 的原话），可折叠、可复制 */
  raw: string;
  /**
   * 后端结构化错误的 code（AppError，如 ai_cancelled = 启动被 stop/新请求取代）；
   * 旧式字符串错误 / RuntimeFailure 载荷则为 null。
   */
  code: string | null;
}

/** 把后端错误翻成结构。两种形态：字符串（`<码>::<人话>`）与对象（安装失败的 `RuntimeFailure`）。 */
export function toAiError(e: unknown): AiError {
  // ① RuntimeFailure 对象（`ai_runtime_install` 的 Err 载荷，Tauri 会原样反序列化）
  if (e != null && typeof e === 'object' && 'summary' in e) {
    const f = e as { step?: string; summary?: string; raw?: string };
    return {
      kind: 'runtime_broken',
      step: f.step ?? null,
      summary: f.summary ?? '安装失败',
      raw: f.raw ?? '',
      code: null,
    };
  }
  // ② 结构化后端错误（AppError: {code, message}）——ai_start 的 ai_cancelled 等。
  //    分支用 code（不再靠中文文案），summary 给 message 供错误卡展示。
  if (e != null && typeof e === 'object' && 'code' in e) {
    const ae = e as { code?: unknown; message?: unknown };
    if (typeof ae.code === 'string' && typeof ae.message === 'string') {
      return { kind: 'other', step: null, summary: ae.message, raw: '', code: ae.code };
    }
  }
  const s = typeof e === 'string' ? e : String(e);
  const i = s.indexOf('::');
  const code = i > 0 ? s.slice(0, i) : '';
  const rest = i > 0 ? s.slice(i + 2) : s;

  if (code === ERR_RUNTIME_MISSING) {
    return { kind: 'runtime_missing', step: null, summary: rest, raw: '', code: null };
  }
  if (code === ERR_RUNTIME_BROKEN) {
    return { kind: 'runtime_broken', ...splitStep(rest), code: null };
  }
  return { kind: 'other', step: null, summary: s, raw: '', code: null };
}

/** 拆 `【步骤】摘要\n\n原话`（形状由 `RuntimeFailure::to_message` 决定） */
function splitStep(text: string): { step: string | null; summary: string; raw: string } {
  const m = /^【(.+?)】([\s\S]*)$/.exec(text.trim());
  if (!m) return { step: null, summary: text, raw: '' };
  const body = m[2] ?? '';
  const cut = body.indexOf('\n\n');
  return cut < 0
    ? { step: m[1] ?? null, summary: body.trim(), raw: '' }
    : { step: m[1] ?? null, summary: body.slice(0, cut).trim(), raw: body.slice(cut + 2).trim() };
}

/** dsh 版本信息（检查更新结果；字段与后端 DshVersionInfo 同名） */
export interface DshVersionInfo {
  /** dsh CLI 是否已安装 */
  dsh_found: boolean;
  /** 当前生效的运行时来源：manual = 用户手动指定（Nexus 不能代为升级） */
  source: RuntimeSource | null;
  /** 本地安装版本（dsh --version 解析；未安装/解析失败为 null） */
  current: string | null;
  /** npm registry 最新稳定版 */
  latest: string | null;
  /** 是否存在可升级的新版本 */
  outdated: boolean;
}
