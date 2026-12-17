import { create } from 'zustand';
import { aiService, toAiError, type AiError } from '../services/aiService';
import { reportError } from '../utils/error';
import { LAYOUT_KEYS, saveLayout, useLayoutStore, type LayoutKey } from './layoutStore';

/** 面板宽度范围（逻辑像素） */
export const AI_PANEL_MIN_W = 320;
export const AI_PANEL_MAX_W = 900;

/**
 * 面板默认宽度。
 *
 * 抽成常量是为了「恢复默认布局」能复用同一个数——重置路径若另写一个字面量，
 * 两处早晚不一致（表现是"恢复默认布局恢复出另一个宽度"）。
 */
const DEFAULT_AI_PANEL_WIDTH = 560;

/** AI 启用记忆在布局库的键前缀（历史遗留：新版本不再写入，仅启动时清残留行） */
const AI_ON_KEY_PREFIX = 'ai_on_';

// ── per-project 记忆缓存（仅本次运行内） ──────────────────────
// 切项目必须**同步**判定目标项目状态（异步读 DB 会制造面板闪烁窗口）。
// 记忆**不落盘**：本次运行内点过机器人头启用 → 切走再切回自动恢复；
// 重启后一律回到未启用——「上次开着」不构成下次自动开的理由，
// 用户没点过机器人头，面板就不该自己弹出来。
//
// 两条记忆分开存（会话归属 ≠ 面板显隐）：
// - aiOnCache：本项目是否启用过 AI（**每个项目独立记忆**，启用 B 不再清掉 A；
//   决定切回该项目时是否自动恢复）
// - aiPanelCache：本项目面板上次是开着还是关着（关面板只是隐藏，会话照跑，但
//   "关着"也要跟着项目走——关掉面板再切走，切回来不该自己弹开）
//
// 多项目会话池：**每个项目一个 dsh 进程**（互不打断）——后端 `AppState.ai` 是
// HashMap<cwd, AiSession>；切到启用过的项目时 ensureRunning 只确保「该 cwd 的会话」
// 在跑（同目录复用，别的项目继续跑）。前端 `runtimes` 是各项目运行态的镜像。
// 顶层 `running/url/starting/...` 只镜像**当前项目**那一份运行态（旧读者照常可用）；
// 图标亮/页面展示仍判 `running && sessionCwd === currentCwd`。

const aiOnCache = new Map<string, boolean>();
const aiPanelCache = new Map<string, boolean>();

/** 项目记忆上限：长时间使用会创建/删除很多项目，缓存必须封顶 */
const MAX_AI_PROJECT_MEMORY = 200;

/** 同步记缓存前淘汰最旧项（Map 保持插入顺序） */
function capMap(map: Map<string, unknown>, max: number) {
  while (map.size >= max) {
    const oldest = map.keys().next().value;
    if (oldest === undefined) break;
    map.delete(oldest);
  }
}

/** 同步读某项目记忆（本次运行内未启用过 → false） */
function aiOnOf(cwd: string): boolean {
  return aiOnCache.get(cwd) ?? false;
}

/** 同步记缓存（仅内存，不持久化）；同时镜像到 store.enabled 供「切换 AI 会话」列表响应 */
function rememberAiOn(cwd: string | null, on: boolean) {
  if (!cwd) return;
  if (!aiOnCache.has(cwd)) capMap(aiOnCache, MAX_AI_PROJECT_MEMORY);
  aiOnCache.set(cwd, on);
  if ((useAiStore.getState().enabled[cwd] === true) === on) return;
  useAiStore.setState((s) => {
    const enabled = { ...s.enabled };
    if (on) enabled[cwd] = true;
    else delete enabled[cwd];
    return { enabled };
  });
}

/** 同步读某项目上次的面板显隐（本次运行内没开过 → false） */
function aiPanelWasOpen(cwd: string): boolean {
  return aiPanelCache.get(cwd) ?? false;
}

/** 同步记面板显隐记忆（仅内存，不持久化；当前项目以 cwd 为键） */
function rememberPanelOpen(cwd: string | null, open: boolean) {
  if (!cwd) return;
  if (!aiPanelCache.has(cwd)) capMap(aiPanelCache, MAX_AI_PROJECT_MEMORY);
  aiPanelCache.set(cwd, open);
}

/**
 * 一个项目的 AI 运行态（多项目会话池在前端的镜像，key = cwd）。
 *
 * 后端每个 cwd 各有一个 dsh 进程 + MCP 服务，可同时运行；切项目只换视图，
 * 不停止别的会话。顶层 `running/url/sessionCwd/starting/lastError/mcpEnabled/mcpError`
 * 是**当前项目**这份运行态的镜像；跨项目状态存在 `runtimes` 里。
 */
export interface AiProjectRuntime {
  running: boolean;
  url: string | null;
  sessionCwd: string | null;
  starting: boolean;
  lastError: AiError | null;
  mcpEnabled: boolean;
  mcpError: string | null;
}

const EMPTY_RUNTIME: AiProjectRuntime = {
  running: false,
  url: null,
  sessionCwd: null,
  starting: false,
  lastError: null,
  mcpEnabled: false,
  mcpError: null,
};

type RuntimeView = Pick<
  AiState,
  'running' | 'url' | 'sessionCwd' | 'starting' | 'lastError' | 'mcpEnabled' | 'mcpError'
>;

function runtimeAt(runtimes: Record<string, AiProjectRuntime>, cwd: string | null): AiProjectRuntime {
  return (cwd ? runtimes[cwd] : undefined) ?? EMPTY_RUNTIME;
}

function viewOf(rt: AiProjectRuntime): RuntimeView {
  return {
    running: rt.running,
    url: rt.url,
    sessionCwd: rt.sessionCwd,
    starting: rt.starting,
    lastError: rt.lastError,
    mcpEnabled: rt.mcpEnabled,
    mcpError: rt.mcpError,
  };
}

/**
 * 更新某个项目的运行态；若它是当前项目，同时镜像到顶层字段。
 *
 * 所有异步回调（start 返回 / status 对账 / stop 收尾）都走这里——后台项目的回调
 * **不会**覆盖当前正在看的项目的状态（多项目会话并存时最关键的隔离）。
 */
function patchRuntime(cwd: string, patch: Partial<AiProjectRuntime>): void {
  useAiStore.setState((s) => {
    const next = { ...runtimeAt(s.runtimes, cwd), ...patch };
    const runtimes = { ...s.runtimes, [cwd]: next };
    return s.currentCwd === cwd ? { runtimes, ...viewOf(next) } : { runtimes };
  });
}

/**
 * 每个 cwd 的启动/停止意图与在途目标（仅本次运行）。
 *
 * 后端按 cwd 的 epoch 解决“进程该不该活着”，前端仍需要“哪个请求是最后意图”的判据；
 * **必须按 cwd 分开**——多项目会话并存时，A 的 start/stop 不能取消 B 的启动。
 * - startSeq：被更新的 start 取代 → 旧请求不要覆盖新状态；
 * - stopSeq：被 stop 取代 → 若 start 还是把会话起来了，补一次 stop；
 * - targetName / pendingName：启动在途时同 cwd 又要求换成另一个显示名 → 完成后追启一次。
 */
interface CwdControl {
  startSeq: number;
  stopSeq: number;
  targetName: string | null | undefined;
  pendingName: string | null | undefined;
}
const aiControls = new Map<string, CwdControl>();

function controlOf(cwd: string): CwdControl {
  let c = aiControls.get(cwd);
  if (!c) {
    if (aiControls.size >= MAX_AI_PROJECT_MEMORY) {
      const oldest = aiControls.keys().next().value;
      if (oldest !== undefined) aiControls.delete(oldest);
    }
    c = { startSeq: 0, stopSeq: 0, targetName: undefined, pendingName: undefined };
    aiControls.set(cwd, c);
  }
  return c;
}

interface AiState {
  /** 面板是否显示（当前项目的展示状态） */
  panelOpen: boolean;
  /** 面板宽度（逻辑像素；拖拽分隔条调节并持久化） */
  panelWidth: number;
  /** 当前项目的 dsh 会话是否在运行（顶层字段只镜像当前项目；全部项目见 runtimes） */
  running: boolean;
  /** 当前项目的会话 URL（子 WebView 导航目标） */
  url: string | null;
  /** 当前项目会话归属的目录（= currentCwd；图标亮 = running && sessionCwd === currentCwd） */
  sessionCwd: string | null;
  /** 当前展示的项目目录 */
  currentCwd: string | null;
  /** 当前展示的项目名（传给后端做 workspace 标题） */
  currentName: string | null;
  /** 正在请求启动（防重复请求 + 面板显示进度） */
  starting: boolean;
  /** dsh 安装/升级进行中：面板主体展示进度；期间禁止启动会话（防撞半安装的二进制） */
  installing: boolean;
  /**
   * 最近一次启动错误（面板展示）。
   *
   * 存**结构**而不是字符串：界面要按"卡在哪一步"给不同的按钮与文案（见 `AiError`）。
   * 原来的 `string` + `msg.includes('未检测到 dsh')` 把文案当协议用——后端改一个字，
   * 界面就静默走错分支（那正是本轮事故里"照着重装一遍还是不行"的成因之一）。
   */
  lastError: AiError | null;
  /**
   * MCP 工具服务是否可用（AI 操作能力）。
   *
   * 工具服务起不来不阻塞聊天，但界面必须能说出"为什么 AI 不能操作 Nexus"——
   * 静默不可用会让用户反复问"帮我启动一下"却得不到原因。
   */
  mcpEnabled: boolean;
  /** 工具服务不可用的原因（正常运行时为 null） */
  mcpError: string | null;
  /** 多项目 AI 运行态（key = cwd）；顶层 running/url/... 是当前项目的那一份镜像 */
  runtimes: Record<string, AiProjectRuntime>;
  /**
   * 启用过 AI 的项目（cwd → true；仅本次运行内记忆，镜像模块级 `aiOnCache`）。
   * 供「切换 AI 会话」列表响应式读取——`aiOnCache` 是普通 Map，单独读它不会触发重渲染。
   */
  enabled: Record<string, boolean>;
  /** 后端在跑会话的 cwd 列表（`ai_sessions` 查询结果；页面重载后仍能发现没访问过的后台会话） */
  liveCwds: string[];

  /**
   * 直接写入错误（供面板在**非启动路径**上展示失败：准备/重装运行时、升级 dsh）。
   * 启动路径自己会在 catch 里写，不需要这个。
   */
  setError: (e: AiError | null) => void;

  /** 挂载引导：载入上次拖拽宽度 + 清理旧版本遗留的 AI 记忆行（记忆本身仅本次运行内） */
  bootstrap: () => Promise<void>;
  /** 切换项目：载入目标项目的运行态镜像 + 应用记忆——本项目启用过 AI 且上次面板
      是开着的 → 自动恢复并确保该项目的会话在跑（别的项目继续跑）；否则面板关。同步判定，无异步窗口 */
  switchProject: (cwd: string | null, name: string | null) => void;
  /** 机器人头按钮：开→启用本项目 AI；关→隐藏面板（会话保留，图标仍亮；记下"关着"） */
  togglePanel: () => void;
  /** 打开/隐藏面板（只动可见性并记下该项目的显隐；隐藏保留会话与记忆） */
  setPanelOpen: (open: boolean) => void;
  /** 停止本项目 AI 会话并关闭（记忆写 0，图标转暗） */
  stop: () => Promise<void>;
  /** 设置面板宽度（限幅 + 立即持久化） */
  setPanelWidth: (width: number) => void;
  /** 确保该 cwd 的会话在跑（多项目会话池：只影响该 cwd；后端幂等：同 cwd 复用 / 已死重启） */
  ensureRunning: (cwd: string | null, projectName?: string | null) => Promise<void>;
  /** 向该 cwd 的后端状态对账（只查不启；切换项目 / 轮询时刷新运行态） */
  refreshRuntime: (cwd: string) => Promise<void>;
  /** 运行时级操作（升级 / 安装 / 卸载 / 切换运行时）会停掉全部会话 → 清空所有项目的运行态镜像 */
  clearRuntimes: () => void;
  /** 与后端对齐「在跑会话」列表（挂载 / 切换 / 打开切换器时调；失败保留上次结果） */
  refreshLiveSessions: () => Promise<void>;
  /** 「切换 AI 会话」入口：把目标项目标记为已启用 + 面板待打开（随后的 switchProject 据此自动开面板并确保会话在跑） */
  markAiOpen: (cwd: string) => void;
  setInstalling: (v: boolean) => void;
}

/**
 * 本项目 AI 会话是否活跃（图标亮 / 页面展示的判据）。
 *
 * 多项目会话池下顶层 `running/url/...` 只镜像当前项目的那一份运行态（见 `patchRuntime` /
 * `switchProject`），但这里仍用 `sessionCwd === currentCwd` 把判据钉在 cwd 上：
 * 切换项目那一拍顶层字段可能还是旧项目的（同步 set 之前），单看 running 会
 * 「在 A 项目点亮 B 项目的图标」。这条判据原先在 AiPanel 与 ProjectDetail 里各推一遍
 * （第 3 处变量名还不同），改判据漏改任一处就是跨项目误亮的难复现缺陷，故收成选择器。
 */
export function selectAiRunningHere(s: AiState): boolean {
  return s.running && s.sessionCwd === s.currentCwd;
}

/**
 * AI 面板是否真的展开（安装进度会强制撑开面板，即使 stop 收过 panelOpen）。
 *
 * 与 AiPanel 的宽度事实源同口径：凡是「面板那一列是否占宽」的判断都必须一致，
 * 否则浮层让位、图标选中态、面板宽度三处会各按各的理解走。
 */
export function selectAiPanelVisible(s: AiState): boolean {
  return s.panelOpen || s.installing;
}

/**
 * 「崩溃自愈」判据：面板开着、当前项目没在跑也没在启动（无 URL、无 error）→ 该补一次 ensureRunning。
 *
 * 必须传入**调用这一刻的 store 快照**并校验 `currentCwd === cwd`，不能拿 render 闭包里的
 * panelOpen / runningHere 拼：快速切项目时，先前那一帧的 panelOpen 还是旧项目的 true，
 * 而 runningHere/url 还是旧项目「启动中」的 false/null，会被误判成「面板开着但本项目没在跑」
 * → 把刚点的项目也启动一个 AI 会话（实测点 A 的 AI 后 0.6s 内点 B 卡片，起了两个 dsh）。
 */
export function shouldSelfHealAiSession(s: AiState, cwd: string | null): boolean {
  return !!cwd
    && s.currentCwd === cwd
    && s.panelOpen
    && !s.starting
    && !selectAiRunningHere(s)
    && !s.url
    && !s.lastError;
}

export const useAiStore = create<AiState>((set, get) => ({
  panelOpen: false,
  panelWidth: DEFAULT_AI_PANEL_WIDTH,
  running: false,
  url: null,
  sessionCwd: null,
  currentCwd: null,
  currentName: null,
  starting: false,
  installing: false,
  lastError: null,
  mcpEnabled: false,
  mcpError: null,
  runtimes: {},
  enabled: {},
  liveCwds: [],

  bootstrap: async () => {
    // 只恢复拖拽宽度。AI 启用记忆已改为「仅本次运行内」：旧版本遗留在布局库的
    // ai_on_* 行不再读取，启动时清空，避免残留行继续误导
    try {
      // 布局读走 layoutStore（共享同一次查库）；写同样走它（统一防抖与错误上报）
      const l = await useLayoutStore.getState().ensureLoaded();
      const saved = Number(l[LAYOUT_KEYS.aiPanelWidth]);
      if (Number.isFinite(saved) && saved > 0) {
        set({ panelWidth: Math.min(Math.max(Math.round(saved), AI_PANEL_MIN_W), AI_PANEL_MAX_W) });
      }
      const legacy: Partial<Record<LayoutKey, string>> = {};
      for (const k of Object.keys(l)) {
        if (k.startsWith(AI_ON_KEY_PREFIX)) legacy[k as LayoutKey] = '';
      }
      if (Object.keys(legacy).length > 0) saveLayout(legacy);
    } catch {
      // 布局库读失败：宽度用默认；记忆本就为空（本次运行尚未启用过任何项目）
    }
    // 注：不再在 bootstrap 里查「某个会话」（多项目会话池）。每个项目的运行态由
    // switchProject 的 refreshRuntime 与面板轮询对齐——重载后切到哪个项目就查哪个 cwd；
    // 但「切换 AI 会话」列表需要知道**所有**在跑会话（页面重载后本进程没访问过的项目也要能列出）。
    void get().refreshLiveSessions();
  },

  switchProject: (cwd, name) => {
    const nextName = name?.trim() || null;
    const prev = get();
    // 把当前项目的运行态快照进 runtimes（正常已由 patchRuntime 镜像；这里兜底）
    let runtimes = prev.runtimes;
    if (prev.currentCwd) {
      runtimes = {
        ...runtimes,
        [prev.currentCwd]: {
          running: prev.running,
          url: prev.url,
          sessionCwd: prev.sessionCwd,
          starting: prev.starting,
          lastError: prev.lastError,
          mcpEnabled: prev.mcpEnabled,
          mcpError: prev.mcpError,
        },
      };
    }
    const next = runtimeAt(runtimes, cwd);
    const willOpen = !!cwd && aiOnOf(cwd) && aiPanelWasOpen(cwd);
    // **一次 set** 完成切换（currentCwd + 目标运行态镜像 + 面板显隐）：
    // 不要先置 panelOpen=false 再置 true——两次渲染之间面板宽度会塌成 0 又撑开，
    // 叠加 WebView 重建就是肉眼可见的闪一下。
    set({
      currentCwd: cwd,
      currentName: nextName,
      runtimes,
      ...viewOf(next),
      panelOpen: willOpen,
      lastError: willOpen ? null : next.lastError,
    });
    // 切换可能伴随会话启停（如用切换器恢复一个已停止的项目）：顺手对齐「在跑会话」列表
    void get().refreshLiveSessions();
    if (!cwd) return;
    // 只查不启：与后端对齐该项目的真实会话状态（重载后 / 后台会话崩溃时恢复图标亮暗）
    void get().refreshRuntime(cwd);
    if (willOpen) {
      // 多项目会话池：只确保「本项目」的会话在跑；别的项目继续跑，不会被打断
      void get().ensureRunning(cwd, nextName);
    }
    // 否则：本项目没启用过 AI，或上次离开时面板是关着的 → 面板保持关
    // （不覆盖显隐记忆：记忆只由用户动作改写，切项目本身不该改偏好）
  },

  togglePanel: () => {
    const { panelOpen, currentCwd, currentName } = get();
    if (panelOpen) {
      // 关闭 = 隐藏：会话与进程保留（图标仍亮），启用记忆保持；只记下"本项目面板关着"
      rememberPanelOpen(currentCwd, false);
      set({ panelOpen: false });
    } else {
      if (!currentCwd) return; // 未选项目不启用
      rememberAiOn(currentCwd, true); // 每项目独立：只记本项目（不再清其它项目）
      rememberPanelOpen(currentCwd, true);
      set({ panelOpen: true, lastError: null });
      void get().ensureRunning(currentCwd, currentName);
    }
  },

  setPanelOpen: (open) => {
    if (open === get().panelOpen) return;
    const { currentCwd, currentName } = get();
    if (open) {
      if (!currentCwd) return;
      rememberAiOn(currentCwd, true); // 每项目独立：只记本项目（不再清其它项目）
      rememberPanelOpen(currentCwd, true);
      set({ panelOpen: true, lastError: null });
      void get().ensureRunning(currentCwd, currentName);
    } else {
      // 隐藏：会话与进程保留；记下"本项目面板关着"，切走再切回不自动弹开
      rememberPanelOpen(currentCwd, false);
      set({ panelOpen: false });
    }
  },

  stop: async () => {
    const { currentCwd } = get();
    if (!currentCwd) return;
    const c = controlOf(currentCwd);
    const myStop = ++c.stopSeq;
    const startSeqAtStop = c.startSeq;
    // 不设 starting 守卫：启动在途时停止 = 取消启动（后端 epoch 自杀，Err「已取消」当正常路径）
    // 先 await 后端停止、成功才落状态：乐观清空会让 UI 显示"会话已停止"而 dsh 进程其实还在跑
    try {
      // 只停当前项目的会话：多项目会话池里别的项目继续跑（不打断）
      await aiService.stop(currentCwd);
    } catch (e) {
      // 会话没停成，界面必须如实说（否则用户以为已停止，进程仍在后台跑）
      reportError('停止 AI 会话失败', e);
      return;
    }
    if (myStop !== c.stopSeq) return; // 期间又点了一次停止/新的 stop 负责收尾
    if (c.startSeq !== startSeqAtStop) return; // 期间已发起新的启动：不要清掉它的状态
    // 记忆标记也只在成功后写：失败时保持"本项目启用过 AI"，避免下次切回来不再自动启动
    rememberAiOn(currentCwd, false);
    c.pendingName = undefined;
    patchRuntime(currentCwd, {
      running: false, url: null, sessionCwd: null, starting: false, lastError: null,
      mcpEnabled: false, mcpError: null,
    });
    if (get().currentCwd === currentCwd) set({ panelOpen: false });
    void get().refreshLiveSessions(); // 列表里去掉刚停掉的这个项目
  },

  setPanelWidth: (width) => {
    const w = Math.min(Math.max(width, AI_PANEL_MIN_W), AI_PANEL_MAX_W);
    set({ panelWidth: w });
    // 拖拽中会高频调用：走统一防抖入口（500ms 窗口内合并为一次写库）
    saveLayout({ [LAYOUT_KEYS.aiPanelWidth]: String(Math.round(w)) });
  },

  ensureRunning: async (cwd, projectName = null) => {
    if (cwd == null) return;
    if (get().installing) return; // 安装 dsh 期间不启会话：npm 替换全局包时启动可能读半装文件
    const c = controlOf(cwd);
    const wantName = projectName?.trim() || null;
    if (runtimeAt(get().runtimes, cwd).starting) {
      // 同一项目已有启动在途：只有「显示名变了」才记下，完成后由下方收敛逻辑追启一次。
      // 其它项目在途的启动不会挡住本项目——控制按 cwd 分开，多项目可并行启动。
      if (wantName !== c.targetName) c.pendingName = wantName;
      return;
    }
    const stopSeqAtStart = c.stopSeq;
    const myStart = ++c.startSeq;
    c.targetName = wantName;
    c.pendingName = undefined;
    patchRuntime(cwd, { starting: true, lastError: null });
    try {
      const s = await aiService.start(cwd, projectName);
      if (c.stopSeq !== stopSeqAtStart) {
        // 启动在途时用户点了停止：只有“没有更新的启动接手”时才补杀，避免误杀新请求
        if (c.startSeq === myStart) {
          if (s.running) void aiService.stop(cwd).catch((e) => reportError('停止 AI 会话失败', e));
          // stop 失败时它不会清 spinner；这里兜底
          patchRuntime(cwd, { starting: false });
        }
        return;
      }
      if (c.startSeq !== myStart) return; // 已有更新的启动接手，不覆盖它的状态
      patchRuntime(cwd, {
        running: s.running,
        url: s.url,
        sessionCwd: s.cwd,
        starting: false,
        lastError: null,
        mcpEnabled: s.mcp.enabled,
        mcpError: s.mcp.error,
      });
      // 新会话起来了 → 对齐「在跑会话」列表（不依赖 runtime 的全局发现：重载/切换器都读它）
      void get().refreshLiveSessions();
    } catch (e) {
      if (c.startSeq !== myStart) return; // 已被更新的启动接手
      if (c.stopSeq !== stopSeqAtStart) { patchRuntime(cwd, { starting: false }); return; } // 已被 stop 取代
      const err = toAiError(e);
      // ai_cancelled = 启动被 stop / 更新请求打断（后端 epoch 自杀）：当正常路径，不展示错误。
      // 主判据是结构化 code；旧式字符串文案 `已取消...` 保留兜底（迁移期两端都认）。
      const cancelled = err.code === 'ai_cancelled' || err.summary.startsWith('已取消');
      if (!cancelled) patchRuntime(cwd, { lastError: err });
      patchRuntime(cwd, { starting: false, running: false, url: null, sessionCwd: null });
    }
    if (c.startSeq !== myStart || c.stopSeq !== stopSeqAtStart) return;
    // 收敛：请求期间同 cwd 的目标显示名变了 → 补一次最新名字的启动
    const pending = c.pendingName;
    if (pending !== undefined && pending !== wantName) {
      c.pendingName = undefined;
      void get().ensureRunning(cwd, pending);
    }
  },

  refreshRuntime: async (cwd) => {
    try {
      const s = await aiService.status(cwd);
      const cur = runtimeAt(get().runtimes, cwd);
      if (cur.starting) return; // 启动在途中：以 start 返回为准，轮询别覆盖
      const next = {
        running: s.running,
        url: s.running ? s.url : null,
        sessionCwd: s.cwd,
        mcpEnabled: s.mcp.enabled,
        mcpError: s.mcp.error,
      };
      if (
        cur.running === next.running
        && cur.url === next.url
        && cur.sessionCwd === next.sessionCwd
        && cur.mcpEnabled === next.mcpEnabled
        && cur.mcpError === next.mcpError
      ) return;
      patchRuntime(cwd, next);
    } catch {
      // 对账失败只是少一次刷新：下一次轮询 / 切换会自愈，不打扰用户
    }
  },

  setInstalling: (v) => set({ installing: v }),

  setError: (e) => {
    const { currentCwd } = get();
    if (currentCwd) patchRuntime(currentCwd, { lastError: e, starting: false });
    else set({ lastError: e, starting: false });
  },

  clearRuntimes: () => {
    set({ runtimes: {}, liveCwds: [], ...viewOf(EMPTY_RUNTIME) });
  },

  refreshLiveSessions: async () => {
    try {
      const list = await aiService.sessions();
      set({
        liveCwds: list
          .map((s) => s.cwd)
          .filter((c): c is string => typeof c === 'string' && c.length > 0),
      });
    } catch (e) {
      // 对账失败保留上次列表（切换器仍能按 runtimes/enabled 展示）；留一条控制台线索
      console.warn('查询 AI 在跑会话列表失败:', e);
    }
  },

  markAiOpen: (cwd) => {
    rememberAiOn(cwd, true);
    rememberPanelOpen(cwd, true);
  },
}));

/**
 * 「恢复默认布局」（设置 > 通用）：把面板宽度贴回默认值。
 *
 * 为什么在这里**订阅**而不是由设置面板去逐个通知各消费方：那样每加一个布局项，
 * 都要记得回去改那个按钮——漏一个的表现是"恢复默认布局对某一项无效"，
 * 而没人会想到问题出在"少写了一行通知"。让每个消费方自己认领自己那一项，
 * 加项时改的就是它自己所在的文件（同 `layoutStore` 的 `LAYOUT_KEYS` 集中登记口径）。
 *
 * 订阅写在 store 定义**之后**：`useAiStore` 是 const，定义前引用会抛 TDZ 错误。
 */
useLayoutStore.subscribe((state, prev) => {
  if (state.resetSeq !== prev.resetSeq) {
    useAiStore.setState({ panelWidth: DEFAULT_AI_PANEL_WIDTH });
  }
});
