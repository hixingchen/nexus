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
// - aiOnCache：本项目是否占用 AI 会话（全局唯一占用制，决定切回是否重启/接管会话）
// - aiPanelCache：本项目面板上次是开着还是关着（关面板只是隐藏，会话照跑，但
//   "关着"也要跟着项目走——关掉面板再切走，切回来不该自己弹开）

const aiOnCache = new Map<string, boolean>();
const aiPanelCache = new Map<string, boolean>();

/**
 * 启动/停止意图序号（仅本次运行）。
 *
 * 后端 epoch 解决“进程该不该活着”，但前端仍需要一个“哪个请求是最后意图”的判据：
 * `ensureRunning` 的 await 可能晚于用户点停止返回，旧代码会无条件把 running 写回 true，
 * 表现为“点了停止，图标又亮起来”。两个计数器分开是因为两种响应要做的收尾不同：
 * - 被新 start 取代：不要动会话（新 start 可能正在复用它）；
 * - 被 stop 取代：如果 start 还是把会话起来了，补一次 stop。
 */
let aiStartSeq = 0;
let aiStopSeq = 0;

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

/** 同步记缓存（仅内存，不持久化） */
function rememberAiOn(cwd: string | null, on: boolean) {
  if (!cwd) return;
  if (!aiOnCache.has(cwd)) capMap(aiOnCache, MAX_AI_PROJECT_MEMORY);
  aiOnCache.set(cwd, on);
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
 * AI 会话全局唯一「占用制」：启用项目 X 时，把所有其它项目的开启记忆清零。
 * 语义：一个项目用 AI 图标打开 = 占用会话，其它项目随之关闭（进程被停，
 * 记忆也被清）——切回它们时面板关闭、图标熄灭，需再点图标才启用。
 * 只清「会话占用」记忆，不动各项目的面板显隐偏好（那是用户自己的开关心意）。
 * 记忆仅本次运行内有效（缓存驱动），启动时缓存为空 = 全部未启用
 */
function occupyAiOn(cwd: string) {
  for (const [key, on] of aiOnCache) {
    if (on && key !== cwd) rememberAiOn(key, false);
  }
  rememberAiOn(cwd, true);
}

interface AiState {
  /** 面板是否显示（当前项目的展示状态） */
  panelOpen: boolean;
  /** 面板宽度（逻辑像素；拖拽分隔条调节并持久化） */
  panelWidth: number;
  /** dsh 会话进程是否在运行（物理真相，跨项目单例） */
  running: boolean;
  /** 会话 URL（子 WebView 导航目标） */
  url: string | null;
  /** 会话进程归属的目录（判断图标亮暗：亮 = running 且 sessionCwd == 当前项目） */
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
  /** 在途请求期间目标变化：记录最新目标，完成后自动追启 */
  pendingTarget: { cwd: string; name: string | null } | null;

  /**
   * 直接写入错误（供面板在**非启动路径**上展示失败：准备/重装运行时、升级 dsh）。
   * 启动路径自己会在 catch 里写，不需要这个。
   */
  setError: (e: AiError | null) => void;

  /** 挂载引导：载入上次拖拽宽度 + 清理旧版本遗留的 AI 记忆行（记忆本身仅本次运行内） */
  bootstrap: () => Promise<void>;
  /** 切换项目：应用目标项目记忆——本项目占用会话且上次面板是开着的 → 自动恢复；
      否则面板关（同步判定，无异步窗口） */
  switchProject: (cwd: string | null, name: string | null) => void;
  /** 机器人头按钮：开→启用本项目 AI；关→隐藏面板（会话保留，图标仍亮；记下"关着"） */
  togglePanel: () => void;
  /** 打开/隐藏面板（只动可见性并记下该项目的显隐；隐藏保留会话与记忆） */
  setPanelOpen: (open: boolean) => void;
  /** 停止本项目 AI 会话并关闭（记忆写 0，图标转暗） */
  stop: () => Promise<void>;
  /** 设置面板宽度（限幅 + 立即持久化） */
  setPanelWidth: (width: number) => void;
  /** 确保会话运行在指定目录（后端幂等：同目录复用/目录变重启/崩溃自愈） */
  ensureRunning: (cwd: string | null, projectName?: string | null) => Promise<void>;
  setInstalling: (v: boolean) => void;
}

/**
 * 本项目 AI 会话是否活跃（图标亮 / 页面展示的判据）。
 *
 * 必须是 `sessionCwd === currentCwd` 而不是单看 running：dsh 物理进程跨项目单例，
 * 进程在别的项目跑时 running 也是 true——用 running 会「在 A 项目点亮 B 项目的图标」。
 * 这条判据原先在 AiPanel 与 ProjectDetail 里各推一遍（第 3 处变量名还不同），
 * 改判据漏改任一处就是跨项目误亮的难复现缺陷，故收成选择器。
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
  pendingTarget: null,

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
    // 与后端对一次账：本进程可能是"热重载/前端重载"后的新 store（内存状态为空），
    // 而 dsh 子进程其实还活着。不查这一次，runningHere 就永远为 false，
    // AiPanel 的"崩溃自愈"守卫（!runningHere && !url && !lastError）也永远不会走到
    // ensureRunning —— 表现为面板空白、进程却在后台跑，用户只能重启应用。
    try {
      const s = await aiService.status();
      set({
        running: s.running,
        url: s.url,
        sessionCwd: s.cwd,
        mcpEnabled: s.mcp.enabled,
        mcpError: s.mcp.error,
      });
    } catch (e) {
      // 查询失败不阻塞启动：只是少一次对账，后续 ensureRunning 仍会按需启动。
      // 只留控制台：这是自动对账（随面板可见性反复触发），失败可由下一次对账修复
      console.error('查询 AI 会话状态失败:', e);
    }
  },

  switchProject: (cwd, name) => {
    const nextName = name?.trim() || null;
    // currentCwd 先切：展示层 runningHere 立即按新项目判定，旧项目页面
    // 不会残留闪现；记忆同步判定（缓存），无异步窗口
    set({ currentCwd: cwd, currentName: nextName });
    if (!cwd) {
      set({ panelOpen: false, lastError: null });
      return;
    }
    if (aiOnOf(cwd) && aiPanelWasOpen(cwd)) {
      set({ panelOpen: true, lastError: null });
      void get().ensureRunning(cwd, nextName);
    } else {
      // 未占用会话，或上次离开时面板是关着的 → 面板保持关（不覆盖显隐记忆：
      // 记忆只由用户动作改写，切项目本身不该改偏好）
      set({ panelOpen: false, lastError: null });
    }
  },

  togglePanel: () => {
    const { panelOpen, currentCwd, currentName } = get();
    if (panelOpen) {
      // 关闭 = 隐藏：会话与进程保留（图标仍亮），占用记忆保持；只记下"本项目面板关着"
      rememberPanelOpen(currentCwd, false);
      set({ panelOpen: false });
    } else {
      if (!currentCwd) return; // 未选项目不启用
      occupyAiOn(currentCwd); // 占用：清其它项目记忆 + 写本项目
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
      occupyAiOn(currentCwd); // 占用：清其它项目记忆 + 写本项目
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
    const myStop = ++aiStopSeq;
    const startSeqAtStop = aiStartSeq;
    // 不设 starting 守卫：启动在途时停止 = 取消启动（后端 epoch 自杀，Err「已取消」当正常路径）
    // 先 await 后端停止、成功才落状态：乐观清空会让 UI 显示"会话已停止"而 dsh 进程其实还在跑
    try {
      await aiService.stop();
    } catch (e) {
      // 会话没停成，界面必须如实说（否则用户以为已停止，进程仍在后台跑）
      reportError('停止 AI 会话失败', e);
      return;
    }
    if (myStop !== aiStopSeq) return; // 期间又点了一次停止/新的 stop 负责收尾
    if (aiStartSeq !== startSeqAtStop) return; // 期间已发起新的启动：不要清掉它的状态
    // 记忆标记也只在成功后写：失败时保持"本项目启用过 AI"，避免下次切回来不再自动启动
    rememberAiOn(currentCwd, false);
    set({
      panelOpen: false, running: false, url: null, sessionCwd: null, lastError: null,
      mcpEnabled: false, mcpError: null,
      // 在途启动若被 stop 取代，它的 finally 可能已经不再写 state；这里兜底收掉 spinner
      starting: false,
      // 明确停止后，不再保留“启动期间记下的待切换目标”，否则下一次启动会误收敛
      pendingTarget: null,
    });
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
    if (get().starting) {
      // 在途请求：记录最新目标，完成后由下方收敛逻辑自动追启
      const p = get().pendingTarget;
      const name = projectName?.trim() || null;
      if (!p || p.cwd !== cwd || p.name !== name) set({ pendingTarget: { cwd, name } });
      return;
    }
    const stopSeqAtStart = aiStopSeq;
    const myStart = ++aiStartSeq;
    set({ starting: true, lastError: null });
    const wantName = projectName?.trim() || null;
    try {
      const s = await aiService.start(cwd, projectName);
      if (aiStopSeq !== stopSeqAtStart) {
        // 启动在途时用户点了停止：只有“没有更新的启动接手”时才补杀，避免误杀新请求
        if (aiStartSeq === myStart) {
          if (s.running) void aiService.stop().catch((e) => reportError('停止 AI 会话失败', e));
          // stop 失败时它不会清 spinner；这里兜底
          set({ starting: false });
        }
        return;
      }
      if (aiStartSeq !== myStart) return; // 已有更新的启动/切换接手，不覆盖它的状态
      set({
        running: s.running,
        url: s.url,
        sessionCwd: s.cwd,
        starting: false,
        lastError: null,
        mcpEnabled: s.mcp.enabled,
        mcpError: s.mcp.error,
        // 这里**不能**顺手清 pendingTarget：请求期间新记下的目标就存在这个字段里，
        // 清掉会让下面的收敛分支永远读到 null，表现为"切项目后面板停在启动中"
        // （sessionCwd 还是老项目 → runningHere=false，且没有自愈路径）
      });
    } catch (e) {
      if (aiStartSeq !== myStart) return; // 已被更新的启动接手
      if (aiStopSeq !== stopSeqAtStart) { set({ starting: false }); return; } // 已被 stop 取代
      const err = toAiError(e);
      // ai_cancelled = 启动被 stop / 更新请求打断（后端 epoch 自杀）：当正常路径，不展示错误。
      // 主判据是结构化 code；旧式字符串文案 `已取消...` 保留兜底（迁移期两端都认）。
      const cancelled = err.code === 'ai_cancelled' || err.summary.startsWith('已取消');
      if (!cancelled) set({ lastError: err });
      set({ starting: false, running: false, url: null, sessionCwd: null });
    }
    if (aiStartSeq !== myStart || aiStopSeq !== stopSeqAtStart) return;
    // 收敛：请求期间目标又变了 → 补一次最新目标的启动。cwd 与项目名都要比：
    // 同一个项目目录换显示名同样需要重启会话（workspace 标题不同）
    const pending = get().pendingTarget;
    if (pending != null && (pending.cwd !== cwd || pending.name !== wantName)) {
      set({ pendingTarget: null });
      void get().ensureRunning(pending.cwd, pending.name);
    }
  },

  setInstalling: (v) => set({ installing: v }),

  setError: (e) => set({ lastError: e, starting: false }),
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
