import { invoke } from '@tauri-apps/api/core';
import { reportError } from '../utils/error';
import { setFrontendLogSink, type FrontendLogLevel } from '../utils/logSink';
import type { ConflictPolicy, PasteResponse } from '../utils/pasteResult';
import type { FileEntry } from '../types/file';
import type { Project } from './service';

/**
 * 系统级调用封装（原生对话框 / 外部程序 / 剪贴板文件）。
 *
 * 为什么单独一个模块：这些命令此前在 5 个组件里各自 `invoke(...)` + 各写一份
 * try/catch + 提示（`open_in_explorer` 5 处、`open_terminal` 3 处、`list_directory` 3 处），
 * 改一次签名/文案要改 5 个文件。放在这里后，组件只调用语义化的函数。
 */

/**
 * 原生目录选择器（由 Rust 侧弹框）。
 *
 * 为什么要走后端：选择结果会被后端记为"用户已确认的目录"，从而允许把它配成项目外的工作目录。
 * 若走前端 `plugin-dialog` + 一个"确认目录"命令，被攻陷的 webview 可以自己确认任意路径，
 * 白名单收口就形同虚设（见 `src-tauri/src/commands/editor.rs` 的"配置路径收口"）。
 */
/**
 * 用途键 → 对话框标题由**后端**决定（SEC-17）：原生对话框无法被网页伪造，用户对它的
 * 信任天然更高，所以标题不能被 IPC 指定——否则被攻陷的 webview 能弹出标题写着
 * 「Nexus 需要访问 …\.ssh 才能继续」的系统级选择框。这里只传用途，不传文案。
 */
export type PickPurpose = 'projectDir' | 'serviceCwd' | 'toolDir';

export function pickDirectory(opts?: { purpose?: PickPurpose; defaultPath?: string }): Promise<string | null> {
  return invoke<string | null>('pick_directory', {
    purpose: opts?.purpose ?? null,
    defaultPath: opts?.defaultPath ?? null,
  });
}

/** 保存对话框的用途键（标题由后端决定，同 `PickPurpose`） */
export type SavePurpose = 'exportTemplates' | 'exportAiRuntime' | 'exportKnowledge';

/** 打开对话框的用途键（标题与扩展名过滤同样由后端决定） */
export type OpenPurpose = 'importAiRuntime' | 'importTemplates' | 'importKnowledge' | 'pickExecutable';

/**
 * 原生文件保存对话框（由 Rust 侧弹框）。
 *
 * 为什么必须走后端（SEC-19）：导出要把文件写到"用户挑的位置"，而这个结论不能由一个
 * IPC 参数说了算——前端 `plugin-dialog` 的 `save()` 拿到的路径经 IPC 回传，服务端分辨不出
 * 它是不是用户刚选的。Rust 侧弹框会把选中的**所在目录**当场记为"已确认"，于是导出到
 * 桌面/文档照常可用，而凭空指定 `C:/Windows/...` 会被白名单拒掉。
 *
 * `defaultName` 只是对话框里的默认文件名，不是写入路径。
 */
export function pickSaveFile(opts?: { purpose?: SavePurpose; defaultName?: string }): Promise<string | null> {
  return invoke<string | null>('pick_save_file', {
    purpose: opts?.purpose ?? null,
    defaultName: opts?.defaultName ?? null,
  });
}

/**
 * 原生文件打开对话框（由 Rust 侧弹框），选中的所在目录当场记为"已确认"。
 *
 * 与 `pickSaveFile` 同一套信任模型：导入时要读用户挑的文件，读取路径同样要过白名单，
 * 而路径不能仅凭 IPC 参数自称"用户选的"。
 */
export function pickOpenFile(opts?: { purpose?: OpenPurpose }): Promise<string | null> {
  return invoke<string | null>('pick_open_file', {
    purpose: opts?.purpose ?? null,
  });
}

/**
 * 当前应用版本号（"关于"与「检查更新」共用）。
 *
 * 为什么由后端答而不是前端读 `package.json`：那是 npm 侧的版本号，与打包出来的安装包
 * 未必同步；后端返回的是 `CARGO_PKG_VERSION`——**这个二进制自己的**版本（见
 * `commands/app.rs::get_app_version`）。
 *
 * 收进本模块是为了守住"IPC 面收敛在 `services/*`"这条可机械审计的规则（SEC-30）：
 * `TitleBar` 原先直接 `invoke('get_app_version')`，那是个只读、无参数、无风险的调用，
 * 但它是全仓仅剩的两处例外之一——新命令照抄这种写法就会绕过服务层。
 */
export function getAppVersion(): Promise<string> {
  return invoke<string>('get_app_version');
}

/**
 * 开机自启是否**对当前这个可执行文件**生效。
 *
 * 判断由后端把 Run 键里的路径与 `current_exe()` 比较：值存在但指向旧路径也算"没开"，
 * 界面上的开关含义是"登录时会启动我现在运行的这份"。
 */
export function getAutostartEnabled(): Promise<boolean> {
  return invoke<boolean>('get_autostart_enabled');
}

/**
 * 开 / 关开机自启。写入的路径**由后端取当前 exe**，前端不能指定——
 * 否则被攻陷的 webview 能把任意程序写进开机启动项。
 */
export function setAutostartEnabled(enabled: boolean): Promise<void> {
  return invoke<void>('set_autostart_enabled', { enabled });
}

/** 在系统资源管理器中打开（失败带原因提示） */
export async function openInExplorer(path: string): Promise<void> {
  try {
    await invoke('open_in_explorer', { path });
  } catch (e) {
    reportError('打开资源管理器失败', e);
  }
}

/**
 * 用系统默认程序打开文件（`.doc` 兜底页用）。
 *
 * **不在这里 catch**：调用方要在页面上原地显示「没有关联程序」这类原因，
 * 提示条一闪而过看不出所以然。路径由后端做白名单 + 句柄级复核，前端传的只是候选。
 */
export function openWithDefaultApp(path: string): Promise<void> {
  return invoke('open_path_with_default_app', { path });
}

/**
 * Nexus 自己的目录（数据库 + 日志）：设置 > 通用 > 数据与日志 显示与打开用。
 *
 * 字段名与后端 `commands/app.rs::AppPaths` 一一对应（响应侧一律 snake_case，
 * 由 `contract.rs` 钉住）。
 */
export interface AppPaths {
  /** 数据目录（`nexus.db` 所在） */
  data_dir: string;
  /** 日志目录 */
  log_dir: string;
  /** 应用日志文件；超过 5MB 轮转为同目录的 `nexus.log.1` */
  log_file: string;
}

/**
 * 读应用自己的数据/日志目录。
 *
 * 为什么问后端要：路径的唯一来源是 `lib.rs::data_dir()`（它认 `NEXUS_DATA_DIR` 覆盖）。
 * 前端自己拼 `~/.nexus`，会让被隔离的实例（端到端验证专用）把用户指向真实数据目录。
 */
export function getAppPaths(): Promise<AppPaths> {
  return invoke<AppPaths>('get_app_paths');
}

/** 「打开数据/日志目录」的用途键（对应后端 `app.rs::app_dir`，**不是路径**） */
export type AppDirKind = 'data' | 'log';

/**
 * 在系统资源管理器中打开应用自己的数据/日志目录。
 *
 * 参数是用途键而不是路径：`~/.nexus` 不在文件访问白名单里，而白名单的模型是
 * "前端不能指定任意路径"——这里收一个路径参数，就等于补上"打开任意目录"的入口
 * （理由与 `pickDirectory` 走后端同一套，见 `commands/app.rs::app_dir`）。
 */
export async function openAppDir(kind: AppDirKind): Promise<void> {
  try {
    await invoke('open_app_dir', { kind });
  } catch (e) {
    reportError('打开目录失败', e);
  }
}

/** 在系统终端中打开（失败带原因提示） */
export async function openTerminal(path: string): Promise<void> {
  try {
    await invoke('open_terminal', { path });
  } catch (e) {
    reportError('打开终端失败', e);
  }
}

/**
 * 粘贴结果类型定义在 `utils/pasteResult.ts`（那里零依赖、可被 node 直接测），
 * 这里只做转发，免得字段名在前后端之外又多出一份手工副本。
 */
export type { PasteResponse } from '../utils/pasteResult';

/** 列目录（文件树 / jar 子树用） */
export function listDirectory(path: string) {
  return invoke<FileEntry[]>('list_directory', { path });
}

/**
 * 用 `paths` 替换「文件树监听目录」集合：只监听这些目录的**直接子项**（非递归）。
 * 只在文件树展开期间由 `services/treeWatch.ts` 调用；失败时由它静默上报，不打断树。
 */
export function setTreeWatchDirs(paths: string[]) {
  return invoke<number>('set_tree_watch_dirs', { paths });
}

/**
 * 把系统剪贴板里的文件粘贴到目标目录。**两阶段**：
 *
 * - `conflictPolicy` 为空 = 探测（后端**一个字节都不落盘**）：有同名冲突就回
 *   `status: 'conflict'`，交给弹框问用户；没冲突就直接粘完。
 * - 定好策略后再调一次，并把探测那轮回传的 `expectedSources` 原样带上——后端只拿它跟
 *   **当前剪贴板**比对（弹框开着时用户可能去别处又复制了一次），**不当作复制输入**
 *   （理由见 `commands/fileops.rs` 的 `PasteResponse`）。
 */
export function pasteFiles(
  targetDir: string,
  conflictPolicy: ConflictPolicy | null,
  expectedSources: string[] | null,
) {
  return invoke<PasteResponse>('paste_files', { targetDir, conflictPolicy, expectedSources });
}

/** 把文件写入系统剪贴板（复制文件本身，不是文本） */
export function copyFilesToClipboard(paths: string[]) {
  return invoke<void>('copy_files_to_clipboard', { paths });
}

/**
 * 删除文件/目录到系统回收站（目录整棵进回收站）。
 *
 * 不在这里 catch：调用方要按成败决定"关掉对应标签 + 刷新父目录"还是"留在确认框里重试"，
 * 所以错误交给它（与 `pasteFiles` 同口径，`openInExplorer` 那种无后续动作的才自带提示）。
 */
export function deletePath(path: string) {
  return invoke<void>('delete_path', { path });
}

/**
 * 在 parentDir 下新建空文件 / 文件夹，返回新路径。
 *
 * 名称校验与同名冲突都由后端判定（`create_new`/`create_dir`），错误原文可直接展示在
 * 弹窗里；返回路径与文件树的路径格式一致（原始父路径 + `/` + 名字）。
 */
export function createFile(parentDir: string, name: string) {
  return invoke<string>('create_file', { parentDir, name });
}

export function createDir(parentDir: string, name: string) {
  return invoke<string>('create_dir', { parentDir, name });
}

/** 重命名文件/目录；同名冲突由后端拒绝（不覆盖），返回新路径。 */
export function renamePath(path: string, newName: string) {
  return invoke<string>('rename_path', { path, newName });
}

/** 回传失败只警告一次：它必然是"整条通道不通"，每次上报都再喊一遍只会把控制台刷满 */
let warnedLogFailure = false;

/**
 * 把一条前端日志送回后端（NEW-28），落进与 Rust 侧**同一条**流水
 * （`~/.nexus/logs/nexus.log`，行首带 `[frontend]` 来源标记）。
 *
 * 为什么需要：打包版既没有控制台也没有 devtools（`tauri` 的 features 里不含 `devtools`），
 * 而 README 承诺的诊断通道此前只覆盖 Rust 侧——最近几轮的真实故障（日志跟随静默停止、
 * 失败态渲染、右键菜单）全发生在前端，一条日志都没留下。
 *
 * 为什么失败只 `console.warn`：这条通道本身不通时没有可行动作，而回传失败再走一遍
 * `reportError` 就是无限递归。去重 / 限流 / 截断 / 换行过滤都在后端
 * （IPC 边界不信任客户端，见 `commands/app.rs::log_frontend`）。
 *
 * 不导出：入口只保留 `utils/error.ts` 的 `reportError` 一处，见下面的注册。
 */
function logFrontend(level: FrontendLogLevel, message: string): void {
  void invoke('log_frontend', { level, message }).catch((e: unknown) => {
    if (warnedLogFailure) return;
    warnedLogFailure = true;
    console.warn('前端日志回传失败（只影响日志，不影响功能）:', e);
  });
}

// 注册进端口（NEW-28）：`utils/error.ts` 是前端错误的**单一出口**，但它不能 import 本模块
// ——本模块 import 了 `reportError`，反向再 import 就成环（理由见 `utils/logSink.ts`）
setFrontendLogSink(logFrontend);

/**
 * 请求退出应用：后端先做非阻塞清理（停服务、关 AI 会话、落库），完成后再真正退出。
 *
 * 为什么不在前端直接 `getCurrentWindow().close()`：窗口关闭会立刻销毁 WebView，
 * 而清理（等进程退出/刷盘）需要时间，用户会看到"服务还在跑但界面没了"。
 * 关闭前的未保存确认由 CloseGuard 负责，这里只负责"确认后怎么退"。
 */
export function prepareExit() {
  return invoke<void>('prepare_exit');
}

/** 通知小窗的语义级别（只影响图标与颜色） */
export type NoticeLevel = 'error' | 'warning' | 'success' | 'info';

/**
 * 窗口不在前台时弹**自制通知小窗**（由后端创建置顶卡片，不依赖 Windows toast）。
 *
 * 是否打扰由后端判断：主窗口可见且聚焦时直接返回 false，不重复弹一条与应用内
 * toast 相同的内容。调用方只管"这件事值得通知"，不用判断焦点。
 */
export async function notifySystem(
  title: string,
  body: string,
  level: NoticeLevel = 'info',
): Promise<boolean> {
  try {
    return await invoke<boolean>('notify_system', { title, body, level });
  } catch (e) {
    // 通知是辅助通道：发不出去时应用内提示/log 仍在。只留控制台，不再弹窗刷屏
    console.warn('[nexus] 通知发送失败:', e);
    return false;
  }
}

/**
 * 把当前选中的项目同步给托盘菜单（启动/停止项的文字与可用状态）。
 *
 * 失败只留控制台：托盘初始化失败时主窗口仍可正常使用，不值得每次切项目弹一次错误。
 */
export async function setTrayProject(projectName: string | null): Promise<void> {
  try {
    await invoke('set_tray_project', { projectName });
  } catch (e) {
    console.warn('[nexus] 更新托盘菜单失败:', e);
  }
}

/**
 * 通知小窗渲染完成：把按内容量出的尺寸交给后端，后端调整窗口并显示
 * （窗口创建时是隐藏的，避免白底闪一下）。
 */
export function noticeReady(width: number, height: number): Promise<void> {
  return invoke<void>('notice_ready', { width, height });
}

/** 点击通知小窗：后端显示主窗口并关闭小窗 */
export function noticeClicked(): Promise<void> {
  return invoke<void>('notice_clicked');
}

// ── 文件夹拖入 / 快捷方式参数 → 创建或定位项目 ──────────────────────

export interface OpenedProject {
  project: Project;
  created: boolean;
}

export interface OpenProjectsResult {
  projects: OpenedProject[];
  errors: string[];
}

/** 后端 `nexus-open-paths` 事件载荷（drop 时带落点，args 时没有） */
export interface OpenPathsEventPayload {
  kind: 'args' | 'drop' | string;
  x?: number | null;
  y?: number | null;
}

/**
 * 消费后端采集到的「打开路径」请求：已有项目直接返回，没有则创建。
 * `accept = false` 用于拖放落点不在项目列表区域时丢弃请求（不建项目）。
 */
export function takePendingProjects(accept: boolean): Promise<OpenProjectsResult> {
  return invoke<OpenProjectsResult>('take_pending_projects', { accept });
}
