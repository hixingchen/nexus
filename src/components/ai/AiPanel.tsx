import { useCallback, useEffect, useRef, useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { Webview, getAllWebviews } from '@tauri-apps/api/webview';
import { open as openUrl } from '@tauri-apps/plugin-shell';
import { LogicalPosition, LogicalSize } from '@tauri-apps/api/dpi';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import {
  useAiStore,
  selectAiRunningHere,
  shouldSelfHealAiSession,
  AI_PANEL_MIN_W,
  AI_PANEL_MAX_W,
} from '../../stores/aiStore';
import { LAYOUT_KEYS, useLayoutStore } from '../../stores/layoutStore';
import { parseAiSessionMode } from '../../utils/aiSession';
import { useUiStore } from '../../stores/uiStore';
import {
  aiService,
  toAiError,
  AI_RUNTIME_PROGRESS_EVENT,
  type AiRuntimeStatus,
  type RuntimeProgress,
} from '../../services/aiService';
import { reportError } from '../../utils/error';
import { showNotification } from '../ui/Toast';
import { RobotIcon } from './RobotIcon';
import { AiSessionSwitcher } from './AiSessionSwitcher';
import { UpdateControl } from './UpdateControl';
import { DshUpdateBanner } from './DshUpdateBanner';
import { AiErrorCard } from './AiErrorCard';
import { AiInjectionModal } from './AiInjectionModal';
import { useDshUpdateNotice } from '../../hooks/useDshUpdateNotice';
import { selectDshUpdateVersion, useDshUpdateStore } from '../../stores/dshUpdateStore';

interface AiPanelProps {
  /** 当前项目的工作目录（dsh web 会话根）；null = 未选项目 */
  cwd: string | null;
  /** 当前项目显示名（dsh workspace 标题：GUI 工作区名 = Nexus 项目名） */
  projectName: string | null;
  /** 当前项目 id（「本轮注入」查看入口用；null = 未选项目） */
  projectId: string | null;
  /** 「切换 AI 会话」里选项目：与点击左侧项目列表同一条选中路径（MainLayout 的 selectedProject* state） */
  onSelectProject: (p: { id: string; name: string; path: string }) => void;
}

/** 左缘细分隔条宽度（DOM） */
const SPLIT_W = 6;
/** Dock 头部高度（DOM） */
const HEADER_H = 36;

/**
 * 子 WebView 唯一标签源。
 *
 * 模块级递增解决**同一页面内**的重挂载/旧标签未释放；再加一个页面实例随机前缀解决
 * **跨页面重载**的撞名：睡眠恢复后 WebView2 渲染进程重启 → 页面重新加载 → 模块计数
 * 从 0 开始，而上一份页面创建的 `ai-panel-1` 仍挂在窗口上（原生控件不随渲染进程消失）。
 * 没有前缀时创建会报 "already exists"，面板打不开、旧页面却还浮在界面上。
 */
const PAGE_TAG = Math.random().toString(36).slice(2, 8);
let wvSeq = 0;
const nextWvLabel = () => `ai-panel-${PAGE_TAG}-${++wvSeq}`;

/**
 * 正在创建中的子 WebView label。
 *
 * 挂载时清理“上一份页面遗留的 ai-panel-*”是异步的：StrictMode 双挂载 / HMR 重挂时，
 * 旧清理的 `getAllWebviews()` 可能在新实例“原生已创建、`wvRef` 尚未赋值”的窗口内返回。
 * 不排除这个 label，就会把新实例当成遗留物关掉，而 effect 之后仍把已关闭实例赋给
 * `wvRef`，面板永久空白。单实例组件，模块级变量安全。
 */
let creatingLabel: string | null = null;

/**
 * 全局弹窗打开期间子 WebView 的暂停标志（模块级：guardedRelayout 等模块函数共用）。
 * true 时一切重贴短路——WebView 应停留在屏外，防止窗口 resize/moved/focus 事件
 * 在弹窗打开期间把它贴回可见区（原生层不受 DOM 遮罩约束）。
 * 单实例组件（全局仅一个 AiPanel），模块级安全。
 */
let modalPause = false;

/**
 * 父页面最近一次交互时间戳（模块级：createEmbeddedWebview 回调与组件共享）。
 * 窗口重新聚焦时据此判定「用户最后是否在主界面」：2 秒内有交互 → 不把系统焦点
 * 交给 dsh（保护主界面输入）；否则认为用户最后在 dsh 面板，执行焦点恢复。
 * 单实例组件（全局仅一个 AiPanel），模块级安全。
 */
let lastParentFocusAt = 0;

/**
 * 焦点恢复命令节流（模块级）：窗口聚焦事件理论上一次触发一次，但 SetFocus 后
 * WebView2 的焦点流转可能连带窗口焦点事件再次派发——500ms 窗口内去重，
 * 防止恢复逻辑循环执行（反复重置焦点会打断中文输入法候选，见 ai_focus_restore.js）
 */
let lastFocusCmdAt = 0;

/**
 * 面板收起（显隐模式：只移屏不销毁）期间的重贴暂停标志：WebView 保留在屏外
 * （OFFSCREEN_X），窗口事件/宽度变化触发的重贴一律短路，防把隐藏的 WebView 贴回
 * 可见区。单实例组件，模块级安全。
 */
let wvHidden = false;

/**
 * 当前处于「展示态」的 WebView label（多项目 WebView 池：同一时刻只有一个实例在槽位里）。
 *
 * 池里停到屏外的旧项目 WebView 仍保留窗口事件监听（resize / moved / focus）与重贴定时器；
 * 它们必须据此短路——否则一次窗口缩放/聚焦就会把屏外的旧页面贴回槽位或抢走键盘焦点。
 */
let activePanelLabel: string | null = null;

/** 多项目 WebView 池上限：最多同时保留几个已加载的旧项目页面（其余淘汰关闭） */
const MAX_POOLED_WEBVIEWS = 3;

interface Bounds { x: number; y: number; width: number; height: number }

/**
 * 子 WebView 的屏外停靠横坐标（逻辑像素）。
 *
 * 原实现把这个值硬编码在 5 处。量级要求是"远到任何窗口摆放都落在屏外"：多屏虚拟
 * 桌面允许负坐标（副屏在主屏左侧时窗口 x 可以是负的），-2000 级仍有落在屏内的可能，
 * -20000 是既有实现验证过的量级。
 */
const OFFSCREEN_X = -20000;

/**
 * 把子 WebView 移到屏外停靠位。
 *
 * 失败只留一行控制台线索，不弹 toast：这里的 catch 是"移屏失败 → WebView 浮在弹窗/
 * 收起的面板之上"这一症状的唯一观测点，静默吞掉则现场毫无线索；但移屏失败在关闭
 * 路径上是常见瞬态（WebView 已在销毁），弹通知会在关面板时刷屏——观测量小、噪音成本高，
 * 所以只进控制台。
 */
function parkOffscreen(wv: Webview): void {
  void wv.setPosition(new LogicalPosition(OFFSCREEN_X, 0)).catch((e) => {
    console.warn(`AI 面板子 WebView(${wv.label}) 移出屏幕失败（可能仍浮在界面上）:`, e);
  });
}

/**
 * 关闭子 WebView（清理路径专用）。
 *
 * 同样不弹 toast：调用点都在销毁/放弃创建的分支上，失败时用户已经看不到副作用
 * （页面本就不该展示），能做的只有留下控制台线索。
 */
async function closeQuietly(wv: Webview): Promise<void> {
  await wv.close().catch((e) => {
    console.warn(`AI 面板子 WebView(${wv.label}) 关闭失败（原生层可能残留）:`, e);
  });
}

/**
 * WebView 铺位同步器：高频调用（拖拽 60fps）下的 IPC 合入器。
 * - 一次至多一发在途 setPosition/setSize（串行，防堆积）
 * - 期间新目标只记最新（尾随合并）——上一发完成后自动补发，**最新矩形必达**
 * - dispose 后全部短路：销毁后任何迟到的 relayout/retry 都不会再把已关 WebView
 *   贴回可见区（防「关闭后页面复活」）
 */
interface BoundsSync {
  readonly disposed: boolean;
  apply(b: Bounds): void;
  dispose(): void;
  /** 暂停/恢复：池里停到屏外的 WebView 必须暂停，恢复展示时再 apply 槽位矩形 */
  setPaused(paused: boolean): void;
}

function createBoundsSync(wv: Webview): BoundsSync {
  let inflight = false;
  let pending: Bounds | null = null;
  let disposed = false;
  let paused = false;
  const pump = async () => {
    if (inflight || pending === null) return;
    inflight = true;
    const b = pending;
    pending = null;
    try {
      await wv.setPosition(new LogicalPosition(b.x, b.y));
      await wv.setSize(new LogicalSize(b.width, b.height));
    } catch {
      /* 窗口/WebView 已销毁等瞬态：忽略 */
    }
    inflight = false;
    if (pending !== null) void pump(); // 在途期间又有新目标 → 补发最新
  };
  return {
    get disposed() { return disposed; },
    apply(b) {
      if (disposed || paused) return;
      pending = b;
      void pump();
    },
    dispose() {
      disposed = true;
      pending = null;
    },
    setPaused(p) {
      paused = p;
      if (p) pending = null; // 暂停：丢弃还没发出的排队矩形（恢复时调用方重新 apply）
    },
  };
}

/**
 * AI 助手停靠面板：以 flex 布局的一列存在（主内容区自动让出宽度，不遮挡任何区域），
 * 点击机器人头开关。dsh web（DeepSeek Harness GUI）以「原生子 WebView」内嵌：
 * - 为什么不用 iframe：打包后父页 origin 是 tauri.localhost，与 dsh 的 localhost
 *   跨站——父页 CSP（default-src 'self'，无 frame-src）直接拦截帧，且 dsh 会话
 *   cookie 为 SameSite=Strict，跨站 iframe 内不收不发 → 401。子 WebView 对 dsh
 *   是顶层导航：不受父页 CSP 约束，Strict cookie 正常携带（dev/打包同一路径）
 * - 会话生命周期由 aiStore 管理：打开启动/切项目重启/关闭隐藏保留/停止关面板；
 *   WebView 本体随「本项目会话在跑 && 面板展开」创建/销毁。原生层不参与 DOM
 *   裁切，关闭时先移出屏幕再 close——close 即使异步/失败也无残留画面
 * - 宽度单一事实来源：静止期 = store.panelWidth（持久化）；拖拽期 = 手动宽度 ref。
 *   React 渲染统一从 ref 取「当前事实」，任何中间渲染都不会用手动宽度打架
 */
export function AiPanel({ cwd, projectName, projectId, onSelectProject }: AiPanelProps) {
  const panelOpen = useAiStore((s) => s.panelOpen);
  const panelWidth = useAiStore((s) => s.panelWidth);
  const url = useAiStore((s) => s.url);
  const starting = useAiStore((s) => s.starting);
  const lastError = useAiStore((s) => s.lastError);
  /** dsh 安装/升级进行中（错误卡与更新弹窗共用的安装入口，进度统一显示在面板主体） */
  const installing = useAiStore((s) => s.installing);
  /** 本项目的会话是否活跃（进程 running 且归属本项目；判据见 selectAiRunningHere） */
  const runningHere = useAiStore(selectAiRunningHere);
  /** MCP 工具服务（AI 操作能力）：不可用时在头部亮黄点并把原因放进 title */
  const mcpEnabled = useAiStore((s) => s.mcpEnabled);
  const mcpError = useAiStore((s) => s.mcpError);
  /** 是否有全局弹窗打开（添加服务/工具库/更新等）——打开时子 WebView 移出屏幕 */
  const anyModalOpen = useUiStore((s) => s.modalCount > 0);

  /**
   * 运行时状态：只在**出错时**拉一次。它要扫目录算占用空间，不该进状态轮询。
   * 错误卡用它拼「复制诊断信息」。
   */
  const [runtimeStatus, setRuntimeStatus] = useState<AiRuntimeStatus | null>(null);
  /** 运行时安装/重装的实时进度（后端按字节推 `ai-runtime-progress`） */
  const [progress, setProgress] = useState<RuntimeProgress | null>(null);
  /** 运行时安装/重装进行中：按钮禁用防重复点，面板主体让位给进度 */
  const [runtimeBusy, setRuntimeBusy] = useState(false);

  // 更新弹窗显隐上提到面板层：头部按钮与顶部横幅的「查看更新」打开同一个弹窗
  const [updateModalOpen, setUpdateModalOpen] = useState(false);
  /** 「本轮注入」查看弹窗：看 AI 每轮收到的现场摘要 + 上轮自检 + 知识目录 + 规则版本 */
  const [injectionOpen, setInjectionOpen] = useState(false);
  /** 静默检查发现的 dsh 新版本（跳过该版本后为空） */
  const dshUpdateVersion = useDshUpdateStore(selectDshUpdateVersion);
  const dshUpdateCurrent = useDshUpdateStore((s) => s.current);
  const dshUpdateSource = useDshUpdateStore((s) => s.source);
  /** 横幅只在有新版且不在安装中时显示；关闭状态由横幅组件按版本号局部管理 */
  const showDshUpdateBanner = !!dshUpdateVersion && !installing;
  // 启动后静默检查 + 面板重开时按 TTL 刷新；结果同时供红点/横幅使用
  useDshUpdateNotice();

  const dockRef = useRef<HTMLDivElement | null>(null);
  const dragStartRef = useRef<{ x: number; w: number } | null>(null);
  /** 拖拽排队帧 + 最新鼠标 X（rAF 帧合并：一帧最多一次布局，避免高频 reflow 卡顿） */
  const rafRef = useRef<number | null>(null);
  const pendingXRef = useRef(0);
  /** 拖拽期的实时宽度（DOM 手动宽度的事实来源，防 React 渲染回跳）；非拖拽期 null */
  const manualWRef = useRef<number | null>(null);

  // ── 子 WebView 生命周期（原生控件层，铺在内容区 DOM 槽的真实矩形上）──
  const wvRef = useRef<Webview | null>(null);
  /** 当前 WebView 的铺位同步器（dispose 后一切迟到写入短路） */
  const syncRef = useRef<BoundsSync | null>(null);
  const createLockRef = useRef<Promise<void> | null>(null);
  /** 窗口事件监听集合（resize/moved/focus）：恢复最小化/移动/缩放后都触发重贴 */
  const unlistenWinRef = useRef<UnlistenFn[]>([]);
  /** 拖拽调宽的清理函数：组件在拖拽途中卸载时恢复 body 样式并拆 window 监听 */
  const resizeCleanupRef = useRef<(() => void) | null>(null);
  /** 内容区 DOM 槽：WebView 以它的真实矩形定位铺位（与头部无错位、随布局变化） */
  const slotRef = useRef<HTMLDivElement | null>(null);
  const [wvReady, setWvReady] = useState(false);
  const [wvError, setWvError] = useState<string | null>(null);
  /** 当前 WebView 对应内容键（url#nonce）与「本 effect 想要的内容键」：
   *  在途创建完成时对照——键不一致 = 创建期间已被关闭/切换/刷新 → 自毁 */
  const createdForRef = useRef('');
  const desiredKeyRef = useRef('');
  /** 刷新计数：头部刷新按钮 → 重建 WebView 重载页面 */
  const [refreshNonce, setRefreshNonce] = useState(0);
  /**
   * 创建重试计数：子 WebView 创建是异步的，创建期间内容键可能又变了——此时刚建好的实例
   * 会自毁，但**必须有人重新发起一次创建**，否则 wvRef 恒为 null、wvReady 恒为 false、
   * wvError 恒为 null，面板停在空白加载态且没有任何自愈路径（CQ-7）。
   */
  const [createNonce, setCreateNonce] = useState(0);

  /**
   * 多项目 WebView 池（key = url#refreshNonce）：切项目时把旧 WebView 移屏存进池里，
   * 切回直接移回槽位（**不重建、不重载 → 不白屏**）。池满淘汰最旧；会话停止/崩溃、
   * 刷新键变化、运行态清空时由 prunePool 销毁对应实例。
   */
  const webviewPoolRef = useRef<Map<string, { wv: Webview; sync: BoundsSync; unlistens: UnlistenFn[] }>>(new Map());
  const webviewPoolOrderRef = useRef<string[]>([]);

  /** 彻底销毁一个 WebView 实例：移屏 → dispose 同步器 → 拆窗口监听 → close。 */
  const disposeWvInstance = useCallback((wv: Webview, sync: BoundsSync | null, unlistens: UnlistenFn[]) => {
    if (sync) sync.dispose(); // 先短路：迟到的 relayout/retry 一律不再写入
    if (activePanelLabel === wv.label) activePanelLabel = null;
    // 先移出可视区再 close：close 是异步的（且可能失败/卡顿），
    // 移屏保证「关闭」在视觉上立即成立，残留只可能是屏外无感句柄
    parkOffscreen(wv);
    for (const un of unlistens) un();
    void closeQuietly(wv);
  }, []);

  const destroyWv = useCallback(() => {
    wvHidden = false;
    const wv = wvRef.current;
    const sync = syncRef.current;
    const unlistens = unlistenWinRef.current;
    syncRef.current = null;
    wvRef.current = null;
    createdForRef.current = '';
    unlistenWinRef.current = [];
    // 注意：不清 desiredKeyRef —— 它代表"当下想要的内容键"，由生命周期 effect 每次运行时写入。
    // 清掉会让在途创建完成时无法判断"要不要补一次创建"（CQ-7）；卸载时在清理函数里显式置空。
    if (wv) disposeWvInstance(wv, sync, unlistens);
    setWvReady(false);
    setWvError(null);
  }, [disposeWvInstance]);

  /**
   * 把当前展示的 WebView 移屏存进池（保留实例与页面状态，切回时直接复用 → 不白屏）。
   * 同步器置 paused，窗口事件/重贴定时器对它不再生效；池超过上限时关闭最旧实例。
   */
  const parkActiveToPool = useCallback(() => {
    const wv = wvRef.current;
    const sync = syncRef.current;
    if (!wv || !sync) { destroyWv(); return; }
    const key = createdForRef.current;
    sync.setPaused(true);
    parkOffscreen(wv);
    if (activePanelLabel === wv.label) activePanelLabel = null;
    const prev = webviewPoolRef.current.get(key);
    if (prev) disposeWvInstance(prev.wv, prev.sync, prev.unlistens);
    webviewPoolRef.current.set(key, { wv, sync, unlistens: unlistenWinRef.current });
    const order = webviewPoolOrderRef.current.filter((k) => k !== key);
    order.push(key);
    while (order.length > MAX_POOLED_WEBVIEWS) {
      const evict = order.shift()!;
      const slot = webviewPoolRef.current.get(evict);
      if (slot) {
        webviewPoolRef.current.delete(evict);
        disposeWvInstance(slot.wv, slot.sync, slot.unlistens);
      }
    }
    webviewPoolOrderRef.current = order;
    wvRef.current = null;
    syncRef.current = null;
    createdForRef.current = '';
    unlistenWinRef.current = [];
    setWvReady(false);
  }, [destroyWv, disposeWvInstance]);

  /** 从池里取回 key 对应的 WebView 并贴回槽位（命中 → true；调用方已确认 panelOpen && showFrame） */
  const activateFromPool = useCallback((key: string): boolean => {
    const slot = webviewPoolRef.current.get(key);
    if (!slot) return false;
    webviewPoolRef.current.delete(key);
    webviewPoolOrderRef.current = webviewPoolOrderRef.current.filter((k) => k !== key);
    wvRef.current = slot.wv;
    syncRef.current = slot.sync;
    createdForRef.current = key;
    unlistenWinRef.current = slot.unlistens;
    activePanelLabel = slot.wv.label;
    slot.sync.setPaused(false);
    wvHidden = false;
    setWvError(null);
    setWvReady(true);
    // 池内页面早已加载完成：直接 apply（不走 showWv 的 2 帧 rAF，早一帧是一帧）
    if (modalPause) {
      parkOffscreen(slot.wv);
    } else {
      const el = slotRef.current;
      const b = el ? boundsFromSlot(el) : null;
      if (b) slot.sync.apply(b);
    }
    return true;
  }, []);

  /** 销毁不在 validKeys 里的池实例（会话已停/崩溃、刷新键已变、运行态已清空） */
  const prunePool = useCallback((validKeys: Set<string>) => {
    for (const [k, slot] of [...webviewPoolRef.current]) {
      if (validKeys.has(k)) continue;
      webviewPoolRef.current.delete(k);
      webviewPoolOrderRef.current = webviewPoolOrderRef.current.filter((x) => x !== k);
      disposeWvInstance(slot.wv, slot.sync, slot.unlistens);
    }
  }, [disposeWvInstance]);

  /** 卸载：销毁当前活动实例 + 池里全部实例（否则屏外 WebView 会残留在窗口上） */
  const destroyAllWvs = useCallback(() => {
    destroyWv();
    for (const slot of webviewPoolRef.current.values()) {
      disposeWvInstance(slot.wv, slot.sync, slot.unlistens);
    }
    webviewPoolRef.current.clear();
    webviewPoolOrderRef.current = [];
  }, [destroyWv, disposeWvInstance]);

  /** 显隐模式的「隐藏」：只移屏保留实例（不 close 不销毁）——重开零重建零闪烁 */
  const hideWv = useCallback(() => {
    wvHidden = true;
    const wv = wvRef.current;
    if (wv) parkOffscreen(wv);
  }, []);

  /** 显隐模式的「显示」：移回槽位（两帧后重贴，等面板宽度过渡布局稳定） */
  const showWv = useCallback(() => {
    wvHidden = false;
    const sync = syncRef.current;
    const slot = slotRef.current;
    if (sync && slot && !sync.disposed) {
      requestAnimationFrame(() => requestAnimationFrame(() => void guardedRelayout(sync, slot)));
    }
  }, []);

  // 挂载引导：恢复宽度 + 载入 per-project 记忆缓存（切换项目零闪烁的前提）；
  // 同时记录父页面交互时间（焦点保护判定用，见 lastParentFocusAt）
  useEffect(() => {
    void useAiStore.getState().bootstrap();

    /**
     * 清掉上一份页面遗留的子 WebView。
     *
     * 睡眠唤醒后 WebView2 渲染进程会重启，页面随之重新加载；而子 WebView 是**挂在窗口上的
     * 原生控件**，不会随页面消失。新页面的状态是全新的（`panelOpen=false`），既不认识它、
     * 也不会回收它——它就以旧矩形浮在界面之上，正好盖住右侧服务面板；再打开 AI 面板时
     * 还会撞上它的旧标签（见 PAGE_TAG 的说明）。
     *
     * 跳过本实例已持有的那个：StrictMode 双挂载时第一次创建可能已经完成，不能误杀。
     */
    let alive = true;
    void getAllWebviews()
      .then((list) => {
        // 卸载后才返回：这次清理已经没有意义，继续执行只会误伤下一个实例
        if (!alive) return;
        const current = wvRef.current?.label;
        return Promise.all(
          list
            .filter((w) =>
              w.label.startsWith('ai-panel-')
              && w.label !== current
              // 正在创建中的实例不属于“遗留物”：原生控件可能已经存在，而 wvRef 还没赋值
              && w.label !== creatingLabel)
            .map((w) => closeQuietly(w)),
        );
      })
      .catch((e) => {
        // 失败时旧页面可能仍浮在界面上：只留控制台线索（与 parkOffscreen 同一口径）
        console.warn('清理遗留 AI 面板 WebView 失败（可能仍浮在界面上）:', e);
      });

    const onParentFocusIn = () => { lastParentFocusAt = Date.now(); };
    document.addEventListener('focusin', onParentFocusIn);
    return () => {
      alive = false; // 让在途的遗留 WebView 清理失效，避免误杀下一个实例
      document.removeEventListener('focusin', onParentFocusIn);
      // 卸载后不得再触发重建（在途创建的 finally 会读这个键）
      desiredKeyRef.current = '';
      // 拖拽途中卸载：恢复 body 的 cursor/user-select 并拆 window 监听
      resizeCleanupRef.current?.();
      destroyAllWvs();
    };
    // 挂载/卸载各一次：bootstrap 与 destroyAllWvs 都是幂等命令，不依赖任何 props/state
  }, [destroyAllWvs]);

  // 项目切换/挂载 → 应用该项目记忆的 AI 状态（开→自动恢复会话；关→面板收起）。
  // 每个项目独立记忆，点击项目卡片按记忆展示，不互相打扰
  useEffect(() => {
    void useAiStore.getState().switchProject(cwd, projectName);
  }, [cwd, projectName]);

  // 进程状态轮询：`running/url` 只在 start/stop 时更新，dsh 在面板打开期间崩溃/被杀时
  // store 仍显示“会话中”，崩溃自愈判据永远不触发。面板可见期间每 5 秒向后端对一次账
  // （只查当前 cwd 的会话——多项目会话池里别的项目的会话不受影响），
  // 发现进程没了就把 url 清空，让下面的自愈 effect 接手。
  useEffect(() => {
    if (!panelOpen || (!runningHere && !url) || !cwd) return;
    const timer = setInterval(() => {
      void useAiStore.getState().refreshRuntime(cwd);
    }, 5000);
    return () => clearInterval(timer);
  }, [panelOpen, runningHere, url, cwd]);

  // 运行时级操作（升级 / 安装 / 卸载 / 切换运行时）后端会停掉**全部**项目会话并广播
  // `ai-sessions-reset`：清空前端各项目的运行态镜像，避免切回别的项目时先闪一串旧 URL。
  // 此后按项目重新 ensureRunning / 对账即可（订阅失败也不致命：切换项目时 refreshRuntime 会纠正）。
  useEffect(() => {
    let unlisten: UnlistenFn | null = null;
    let alive = true;
    void listen('ai-sessions-reset', () => {
      const st = useAiStore.getState();
      st.clearRuntimes();
      void st.refreshLiveSessions();
    })
      .then((fn) => { if (alive) unlisten = fn; else fn(); })
      .catch(() => { /* 订阅失败：切换项目时的 refreshRuntime 仍会对账纠正 */ });
    return () => { alive = false; unlisten?.(); };
  }, []);

  // 崩溃自愈：面板开着、本项目应运行（无 error）但进程不在了 → 自动重启
  // （覆盖 dsh 崩溃/被杀后无项目切换动作的场景，避免卡在假 spinner）
  //
  // 判据全部读 effect 执行这一刻的 store（见 shouldSelfHealAiSession）：上面的 [cwd]
  // switchProject effect 先把 store 换成目标项目，而本 effect 闭包里的 panelOpen /
  // runningHere / url 还是切换前那一帧的旧值——用旧闭包会误判成崩溃，把刚点的卡片
  // 也启动一个 AI 会话（实测 A→B 0.6s 内起了两个 dsh）。
  useEffect(() => {
    const st = useAiStore.getState();
    if (shouldSelfHealAiSession(st, cwd)) {
      void st.ensureRunning(cwd, st.currentName);
    }
  }, [panelOpen, runningHere, url, cwd, lastError, starting, projectName]);

  // 关闭兜底：以 DOM 为最终裁决强制收 0，杜绝「点了关闭面板还在」（拖拽残留也算）。
  //
  // **但 installing 期间不兜底**：安装/更新会先把进度显示在面板主体上（`installing` 撑住宽度），
  // 而**升级路径还必须先 `stop()`**（Windows 文件锁），stop 会把 `panelOpen` 置 false——
  // 原来这条无视 installing 直接收 0，于是"一点更新面板就没了"、进度卡根本没机会显示。
  // 安装路径没有 stop，所以看不到这个现象（用户实测正是这样报告的）。
  // 用户自己按 ✕ 的场合不受影响：`handleHide` 会先把 installing 置 false 再收面板，
  // 两个都为 false，这条照样生效（关闭必达）。
  useEffect(() => {
    if (!panelOpen && !installing) {
      manualWRef.current = null;
      if (dockRef.current) dockRef.current.style.width = '0px';
    }
  }, [panelOpen, installing]);

  // 仅当进程归属本项目时才展示其页面（sessionCwd 判别）
  const showFrame = runningHere && !!url;

  // WebView 生命周期（多项目 WebView 池）：
  // - 本项目会话在跑 && 面板展开：目标内容键的 WebView 已在池里 → 移回槽位（零重建、零白屏）；
  //   没有 → 新建（唯一需要加载页面的路径）。
  // - 切项目：旧项目的 WebView 移屏进池（不销毁）→ 切回时即时可见；池里已不再对应任何
  //   在跑会话的实例（停止 / 崩溃 / 刷新键变化 / 运行态清空）→ 淘汰销毁。
  // - 收起（panelOpen=false）或会话不属于本项目 → 显隐优先：同 key 只移屏保留（hideWv），
  //   重开直接移回（showWv）——不重建、不重新加载；不同 key 则先入池。
  useEffect(() => {
    const key = url ? `${url}#${refreshNonce}` : '';
    desiredKeyRef.current = key;
    // 池的有效性：仍属于「某个在跑会话 + 当前刷新键」的内容键才保留
    const valid = new Set<string>();
    for (const rt of Object.values(useAiStore.getState().runtimes)) {
      if (rt.running && rt.url) valid.add(`${rt.url}#${refreshNonce}`);
    }
    prunePool(valid);
    if (!panelOpen || !showFrame || !url) {
      if (wvRef.current && createdForRef.current === key) {
        hideWv(); // 仅显隐：保留实例移屏，重开零重建
      } else if (wvRef.current) {
        parkActiveToPool(); // 切走 / 停止：旧页面移屏留池（若会话已停，下面 prune 会回收）
        prunePool(valid);
      }
      return;
    }
    if (wvRef.current) {
      if (createdForRef.current === key) {
        showWv(); // 已保留的 WebView：移回原位，无需重建
        return;
      }
      parkActiveToPool(); // 旧项目 WebView 入池：不销毁 → 切回即时可见（不白屏）
      prunePool(valid);
    }
    if (activateFromPool(key)) return; // 命中池：直接移回槽位，不重建不重载
    if (createLockRef.current) return; // 上一次创建仍在途，等它完成（完成后会自查；键变了则由它补建）
    // 弹窗打开期间**不创建**：子 WebView 创建即按槽位可见（随后才开始加载页面），
    // 若创建落在弹窗期间，页面加载完成的那一瞬会先露出来、再被移屏——用户实测的
    // "闪一下然后隐藏"。推迟到弹窗全部关闭后创建，弹窗期间面板保持加载态即可。
    // （创建在途时弹窗才打开的窄窗口仍走下方"创建后立即移屏"兜底。）
    if (anyModalOpen) return;
    const slot = slotRef.current;
    if (!slot) return;
    setWvError(null);
    createLockRef.current = (async () => {
      try {
        // currentCwd 从 store 读而不是闭包里的 cwd：避免把 cwd 加进本 effect 的依赖
        // （切项目时 currentCwd 会先变、url 稍后才变，提前重建一次是纯浪费）。
        // 打开方式同理在创建这一刻读一次：改了设置后下一次建 WebView 生效。
        const resumeSession =
          parseAiSessionMode(useLayoutStore.getState().values?.[LAYOUT_KEYS.aiSessionMode]) === 'resume';
        const { wv, sync, unlistens } = await createEmbeddedWebview(
          url, slot, useAiStore.getState().currentCwd, resumeSession,
        );
        if (desiredKeyRef.current !== key || !useAiStore.getState().panelOpen) {
          // 创建期间被收起/切项目/刷新 → 不展示过期页面，自毁
          sync.dispose();
          for (const un of unlistens) un();
          await closeQuietly(wv);
          return;
        }
        wvRef.current = wv;
        syncRef.current = sync;
        createdForRef.current = key;
        unlistenWinRef.current = unlistens;
        activePanelLabel = wv.label;
        // 创建在途时弹窗才打开（上面已挡住"先开弹窗再创建"）：创建完成后立即移屏，
        // 只保留 IPC 往返这一小段可见窗口
        if (modalPause) parkOffscreen(wv);
        setWvReady(true);
      } catch (e) {
        setWvError(e instanceof Error ? e.message : String(e));
      } finally {
        createLockRef.current = null;
        // 键在创建在途时又变了（用户切项目/刷新/收起再打开）：本次实例已自毁或已过期，
        // 这里补发一次创建，否则没人再发起，面板会永久停在"没有 WebView"的状态（CQ-7）。
        // **只比较本次尝试的 key**：创建本身失败时 createdForRef 仍是旧值，若拿它比较会
        // 把每一次失败都当成"键变了"再试一次——WebView2 初始化/窗口已销毁等持久故障会
        // 变成无退避的忙循环。失败交给错误卡上的刷新/重试入口。
        const want = desiredKeyRef.current;
        if (want !== '' && want !== key) setCreateNonce(n => n + 1);
      }
    })();
    // 依赖即触发源：只有"该不该有 WebView / 该载哪个内容键 / 弹窗是否仍打开"变化才重跑
    // （弹窗关闭后必须重跑一次，补上被推迟的创建；纯移屏/宽度重贴由各自 effect 处理）
  }, [panelOpen, showFrame, url, refreshNonce, createNonce, anyModalOpen, hideWv, showWv, parkActiveToPool, prunePool, activateFromPool]);

  // 全局弹窗打开：子 WebView 移出屏幕——原生子 WebView 不受 DOM 遮罩（z-index）
  // 约束，不移走则弹窗打开期间 dsh 页面仍可点击操作。纯移动不销毁：会话进程与
  // 页面状态保留（聊天记录/生成中内容不受影响），弹窗全部关闭后两帧重贴回槽位。
  // modalPause 同步暂停一切重贴，防窗口事件在弹窗期间把它贴回可见区。
  useEffect(() => {
    modalPause = anyModalOpen;
    if (anyModalOpen) {
      const wv = wvRef.current;
      if (wv) parkOffscreen(wv);
    } else {
      const sync = syncRef.current;
      const slot = slotRef.current;
      if (sync && slot && !sync.disposed) {
        // 等两帧让 DOM 布局稳定后再贴回（与 relayoutNow 同策略）
        requestAnimationFrame(() => requestAnimationFrame(() => void guardedRelayout(sync, slot)));
      }
    }
  }, [anyModalOpen]);

  // 面板宽度变化（拖拽松手落 store）/ 更新横幅显隐 → WebView 重贴槽位
  // （横幅在 DOM 里占一行，槽位矩形会变；原生 WebView 不会自己跟随布局）
  useEffect(() => {
    if (panelOpen && wvReady && syncRef.current && slotRef.current) {
      void guardedRelayout(syncRef.current, slotRef.current);
    }
    // 依赖即触发源：面板宽度落 store、横幅出现/消失后重贴一次；同步器/槽位 ref 变化不触发
  }, [panelOpen, wvReady, panelWidth, showDshUpdateBanner]);

  /** 由鼠标 X 计算夹取后的宽度（主内容至少留 420px） */
  const clampWidth = (startX: number, startW: number, curX: number) => {
    const maxW = Math.min(AI_PANEL_MAX_W, Math.max(AI_PANEL_MIN_W, Math.floor(window.innerWidth - 420)));
    return Math.min(Math.max(startW + (startX - curX), AI_PANEL_MIN_W), maxW);
  };

  // 左缘分隔条拖拽调宽
  // rAF 帧合并：mousemove 高频触发（可达 1000Hz），每帧至多应用一次宽度。
  // 拖拽期宽度只写 manualWRef + DOM（不经 store，避免每帧 React 渲染）；
  // WebView 走同步器尾随合并，最新宽度必达且不堆积
  const onResizeStart = (e: React.MouseEvent) => {
    e.preventDefault();
    // 上一轮拖拽若因异常没收到 mouseup，先收掉它的监听与 body 样式
    resizeCleanupRef.current?.();
    dragStartRef.current = { x: e.clientX, w: useAiStore.getState().panelWidth };
    document.body.style.cursor = 'col-resize';
    document.body.style.userSelect = 'none';

    /** 结束标记：mouseup / blur / 卸载 任一先到即拆监听，重复调用安全 */
    let finished = false;

    const removeListeners = () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
      window.removeEventListener('blur', onUp);
    };

    /** 单出口：恢复 body 样式、取消排队帧、拆监听。卸载时也走这里。 */
    const cleanup = () => {
      if (finished) return;
      finished = true;
      if (rafRef.current !== null) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      manualWRef.current = null;
      dragStartRef.current = null;
      document.body.style.cursor = '';
      document.body.style.userSelect = '';
      removeListeners();
      if (resizeCleanupRef.current === cleanup) resizeCleanupRef.current = null;
    };
    resizeCleanupRef.current = cleanup;

    const onUp = () => {
      if (finished) return;
      try {
        const d = dragStartRef.current;
        // 松手：以最终鼠标位置落 store 并清除手动宽度（渲染回归 store 事实源）
        if (d && dockRef.current) {
          const finalW = clampWidth(d.x, d.w, pendingXRef.current);
          dockRef.current.style.width = finalW + 'px';
          useAiStore.getState().setPanelWidth(finalW);
        }
      } finally {
        cleanup();
      }
    };

    const onMove = (ev: MouseEvent) => {
      // 无按键的移动 = 松手事件丢失（在窗口外或原生子 WebView 上松手收不到 mouseup），
      // 按松手处理——否则后续无按键移动会继续改宽
      if (ev.buttons === 0) { onUp(); return; }
      if (!dragStartRef.current) return;
      pendingXRef.current = ev.clientX; // 只记最新坐标
      if (rafRef.current !== null) return; // 已有排队帧，等下一帧
      rafRef.current = requestAnimationFrame(() => {
        rafRef.current = null;
        const d = dragStartRef.current;
        if (!d || !dockRef.current) return;
        const w = clampWidth(d.x, d.w, pendingXRef.current);
        manualWRef.current = w;
        dockRef.current.style.width = w + 'px';
        // WebView 同步跟随（原生层不随 DOM 重排；同步器保证拖拽中合入到最新值）
        const sync = syncRef.current;
        const slot = slotRef.current;
        if (sync && slot && !sync.disposed) {
          const b = boundsFromSlot(slot);
          if (b) sync.apply(b);
        }
      });
    };

    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
    // 拖拽中切走窗口（alt-tab）收不到 mouseup，用 blur 兜底结束
    window.addEventListener('blur', onUp);
  };

  /** 刷新/重启：后端幂等重启会话（崩溃自愈/切目录）→ URL 变化自动重建 WebView；
   *  页面 JS 崩了但进程在时，刷新键递增同样重建页面 */
  const handleRefresh = () => {
    void useAiStore.getState().ensureRunning(cwd, projectName);
    setRefreshNonce((n) => n + 1);
  };

  /** 停止本项目 AI 会话并关闭（图标转暗；再点机器人头重新启用） */
  const handleStop = () => { void useAiStore.getState().stop(); };

  /**
   * 在系统默认浏览器中打开当前会话。
   * 会话 URL 形如 http://localhost:<port>/?token=…，token 由浏览器自己握手换成
   * 会话 cookie（内嵌 WebView 走的是同一条路），因此外链同样直接登录；
   * 与内嵌面板是同一个 dsh 会话，两边可同时开着。URL 未就绪时为空操作。
   */
  const handleOpenInBrowser = () => {
    const target = useAiStore.getState().url;
    if (!target) return;
    openUrl(target).catch((e) => {
      reportError('在浏览器中打开失败', e, { duration: 5000 });
    });
  };

  /** 关闭面板 = 隐藏（会话与进程保留，图标保持亮；真停止用方块按钮）。
   *  installing 期间也收（进度卡让位）：后端升级不可中断，完成后仍弹成功通知 */
  const handleHide = () => {
    const st = useAiStore.getState();
    // 先移屏再收宽度：原生 WebView 盖在 DOM 之上，宽度收起的瞬间主内容区立即
    // 扩展，若 WebView 还贴在原位置会短暂浮在扩展区上（闪烁）——先让它离开视线
    const wv = wvRef.current;
    if (wv) parkOffscreen(wv);
    if (st.installing) {
      // 安装期间用户自己关的：装完**不要**擅自把面板弹回来（那会覆盖用户的明确动作），
      // 但会话该回来还是要回来——见 restoreAfterInstall
      hiddenByUserRef.current = true;
      st.setInstalling(false);
    }
    st.setPanelOpen(false);
  };

  /**
   * 本次安装期间**用户自己**按过 ✕ 吗（`handleHide` 置位，`handleInstallDsh` 开头重置）。
   *
   * 用它把两种"面板是关着的"区分开：`stop()` 收的（要恢复）vs 用户自己关的（不要动）。
   * 用 ref 而不是 state：它只在异步收尾里被读，不需要触发重渲染。
   */
  const hiddenByUserRef = useRef(false);

  /**
   * 安装/升级的收尾：**把"面板显隐"与"会话要不要回来"当成两件事**。
   *
   * 为什么要分开：`stop()`（升级前必须停会话，Windows 文件锁）会把面板一起收掉，
   * 但用户也可能**在安装期间自己按 ✕**——`handleHide` 的注释写着"安装期间也收
   * （进度卡让位）：后端升级不可中断，完成后仍弹成功通知"，即用户的关闭应当被尊重。
   * 原来无条件 `setPanelOpen(true)` 会把它弹回来，等于覆盖用户的明确动作。
   *
   * 而 ✕ 的语义是"隐藏面板，会话保留"（见 `aiStore.togglePanel` 的注释），
   * 所以**就算面板不恢复，升级前在跑的会话也必须带回来**，否则 AI 会静默死掉。
   */
  const restoreAfterInstall = (wasOpen: boolean, sessionWasStopped: boolean) => {
    const s = useAiStore.getState();
    const wantPanel = wasOpen && !hiddenByUserRef.current;
    if (wantPanel && !s.panelOpen) {
      // 面板被 stop() 收掉了、但它该开 → 恢复展开（setPanelOpen 内部会 ensureRunning）
      void s.setPanelOpen(true);
    } else if (s.currentCwd && (wantPanel || sessionWasStopped)) {
      // 面板已经开着（错误卡场景：装完接着启会话，ensureRunning 开头会清掉旧 lastError）
      // 或：面板被用户自己收掉、但升级前有会话在跑 → 只把会话带回来，面板保持收起
      void s.ensureRunning(s.currentCwd, s.currentName);
    }
  };

  /**
   * 安装/升级 dsh 的唯一执行入口（错误卡「安装 dsh」与更新弹窗「升级到 vX」
   * 都调它）：进度统一显示在面板主体（store.installing 撑住 dock 展开）。
   * 会话在跑 → 先停（Windows 文件锁；stop 会收面板，但 installing 分支盖住
   * 内容区并保持宽度，视觉连续）；装完自动启动「当前项目」的会话；
   * 升级场景 stop 清了启用记忆 → 会话照常启动，但切走再切回需重开（既有语义）
   */
  const handleInstallDsh = async () => {
    if (useAiStore.getState().installing) return;
    const wasOpen = useAiStore.getState().panelOpen; // 安装前记住面板状态（升级需停会话会收面板）
    hiddenByUserRef.current = false;                 // 新一轮安装：重新计"用户是否自己关过"
    useAiStore.getState().setInstalling(true);
    // 升级前有会话在跑 → 它会被 stop() 停掉，收尾时必须带回来（见 restoreAfterInstall）
    const sessionWasStopped = useAiStore.getState().running || useAiStore.getState().starting;
    try {
      const st = useAiStore.getState();
      if (sessionWasStopped) await st.stop();
      await aiService.upgrade();
      useAiStore.getState().setInstalling(false);
      // 装的就是 @latest：立刻撤掉红点/横幅，不等下一次联网检查
      useDshUpdateStore.getState().clearOutdated();
      showNotification({ variant: 'success', title: 'dsh 安装完成', duration: 3000 });
      restoreAfterInstall(wasOpen, sessionWasStopped);
    } catch (e) {
      useAiStore.getState().setInstalling(false);
      reportError('dsh 安装/升级失败', e, { duration: 8000 });
      // 失败也必须收尾（原来只在成功分支做）：升级前若会话在跑，`stop()` 已经把面板收掉，
      // 而**失败时用户最需要的就是回到面板**——看失败原因、或点「安装 dsh」重试。
      // 不恢复的话现象就是"点升级 → 面板消失"，只剩一条会飘走的 toast。
      // 会话照常带回来：dsh 还能用就继续跑，起不来则落到错误卡（带原因与重试入口）。
      restoreAfterInstall(wasOpen, sessionWasStopped);
    }
  };

  /** 出错时拉一次运行时状态（拼「复制诊断信息」用；成功路径不拉，免得白扫一遍目录） */
  useEffect(() => {
    if (!lastError) return;
    let alive = true;
    aiService
      .runtimeStatus()
      .then((s) => { if (alive) setRuntimeStatus(s); })
      .catch(() => { /* 诊断信息是锦上添花，拿不到就不带那一段 */ });
    return () => { alive = false; };
  }, [lastError]);

  /**
   * 安装进度：后端按字节推（curl 正在下多少 + 走到哪一步）。
   *
   * 为什么非要有进度：首次要下约 300MB，而**没有进度的转圈和"卡死"是分不出来的**——
   * 用户这一整轮的困惑，底色就是"不知道它在干嘛"。
   */
  useEffect(() => {
    let unlisten: UnlistenFn | null = null;
    let alive = true;
    void listen<RuntimeProgress>(AI_RUNTIME_PROGRESS_EVENT, (ev) => setProgress(ev.payload))
      .then((fn) => { if (alive) unlisten = fn; else fn(); })
      .catch((e) => reportError('订阅 AI 运行时进度失败', e));
    return () => { alive = false; unlisten?.(); };
  }, []);

  /**
   * 准备 / 重新安装 AI 运行时（错误卡上的主操作）。
   *
   * 装完自动接着启会话：用户的意图是"我要用 AI"，不是"我要装个东西"——
   * 让他装完再自己点一次，等于把一次操作拆成两次。
   */
  const handleInstallRuntime = async () => {
    if (runtimeBusy) return;
    setRuntimeBusy(true);
    setProgress(null);
    try {
      await aiService.runtimeInstall();
      const s = useAiStore.getState();
      showNotification({ variant: 'success', title: 'AI 运行时就绪', duration: 3000 });
      if (s.currentCwd) void s.ensureRunning(s.currentCwd, s.currentName);
    } catch (e) {
      useAiStore.getState().setError(toAiError(e));
    } finally {
      setRuntimeBusy(false);
      setProgress(null);
    }
  };

  /**
   * 清除手动指定的运行时，回到自带那份（错误卡上的退路，见 AiErrorCard 的说明）。
   * 清完接着启会话：用户的意图同样是"我要用 AI"。
   */
  const handleClearManual = async () => {
    if (runtimeBusy) return;
    setRuntimeBusy(true);
    try {
      setRuntimeStatus(await aiService.runtimeClearManual());
      const s = useAiStore.getState();
      showNotification({ variant: 'success', title: '已回到自带运行时', duration: 3000 });
      if (s.currentCwd) void s.ensureRunning(s.currentCwd, s.currentName);
    } catch (e) {
      useAiStore.getState().setError(toAiError(e));
    } finally {
      setRuntimeBusy(false);
    }
  };

  // 宽度唯一事实来源：拖拽期 = manualWRef（DOM 已应用，React 渲染读到同一值，
  // 不覆盖不跳变）；静止期 = store（持久化）。关闭/无面板 → 0
  // runtimeBusy 与 installing 同理：运行时正在装时面板要让位给进度，不能因为
  // 用户此刻没展开就把它收成 0 宽（那会让"装到哪了"彻底看不见）
  const widthFact = manualWRef.current ?? (panelOpen || installing || runtimeBusy ? panelWidth : 0);

  return (
    <>
    <div
      ref={dockRef}
      className="relative h-full flex flex-shrink-0 bg-nexus-surface overflow-hidden"
      // 隐藏 = 宽度收成 0 而非卸载：DOM 头部/状态卡保持挂载；内容区的原生
      // WebView 被移出屏幕（保留实例，见 hideWv，重开移回零重建）。
      // 会话进程保留，重开秒显。安装 dsh 期间即使面板被 stop 收起也保持展开：
      // 进度 spinner 不能没地方显示（点 X 可随时放弃进度显示，见 handleHide）。
      // 注意：不做宽度过渡动画——原生子 WebView 与 CSS 动画天然不同步
      // （重贴会写入过渡中间宽度导致错位）；显隐零闪烁由「保留实例」保证
      style={{ width: widthFact }}
    >
      {/* ── 左缘细分隔条：整高可见（在 WebView 之外，可直接拖拽调宽） ── */}
      <div
        className="relative h-full flex-shrink-0 cursor-col-resize select-none group flex flex-col items-center"
        style={{ width: SPLIT_W }}
        title="拖拽调整宽度"
        onMouseDown={onResizeStart}
      >
        <div className="absolute inset-y-0 left-1/2 -translate-x-1/2 w-px bg-nexus-border group-hover:bg-nexus-accent/70 transition-colors" />
      </div>

      {/* ── 面板内容列 ── */}
      <div className="relative flex-1 min-w-0 flex flex-col">
        {/* ── 头部 ── */}
        <div className="flex items-center gap-1.5 px-3 border-b border-nexus-border flex-shrink-0 select-none" style={{ height: HEADER_H }}>
          <span className="w-5 h-5 flex items-center justify-center text-nexus-accent">
            <RobotIcon size={14} />
          </span>
          <span className="flex-1 truncate text-[12px] text-nexus-text-muted" title="AI 助手（DeepSeek Harness）">
            AI 助手
            {runningHere && <span className="ml-2 text-[10.5px] text-emerald-500/90">● 会话中</span>}
            {runningHere && !mcpEnabled && (
              <span
                className="ml-2 text-[10.5px] text-amber-500/90 cursor-help"
                title={mcpError ?? 'AI 操作能力不可用（MCP 工具服务未启动）'}
              >
                ● 工具不可用
              </span>
            )}
          </span>
          {/* 开着 AI 的项目不止一个时出现：查看哪些项目的 AI 开着，点一行切过去（安装中不给切） */}
          {!installing && <AiSessionSwitcher currentCwd={cwd} onSelectProject={onSelectProject} />}
          <button
            className="w-6 h-6 flex items-center justify-center rounded text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/60"
            title="查看本轮注入给 AI 的内容（现场摘要 / 上轮自检 / 知识目录 / 规则版本）"
            onClick={() => setInjectionOpen(true)}
          >
            <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
              <path d="M1.2 6s1.8-3.2 4.8-3.2S10.8 6 10.8 6 9 9.2 6 9.2 1.2 6 1.2 6Z" />
              <circle cx="6" cy="6" r="1.4" />
            </svg>
          </button>
          <button
            className="w-6 h-6 flex items-center justify-center rounded text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/60"
            title="刷新 / 重启会话"
            onClick={handleRefresh}
          >
            <svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round">
              <path d="M10 6a4 4 0 1 1-1.17-2.83" />
              <polyline points="10,1.5 10,4 7.5,4" />
            </svg>
          </button>
          {/* 检查更新（dsh 引擎版本）：确认升级后由 onInstall 统一走面板主体进度 */}
          <UpdateControl
            open={updateModalOpen}
            onOpenChange={setUpdateModalOpen}
            onInstall={() => void handleInstallDsh()}
          />
          {/* 在系统浏览器中打开当前会话（URL 自带 token，握手后即登录）：
              无会话时点击为空操作、title 说明原因（不用 disabled，Chromium 对 disabled 元素不弹 title） */}
          <button
            className="w-6 h-6 flex items-center justify-center rounded text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/60"
            title={url ? '在浏览器中打开' : 'AI 会话未启动，暂无可打开的页面'}
            onClick={handleOpenInBrowser}
          >
            <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
              <path d="M9 7v2.5a1 1 0 0 1-1 1H2.5a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1H5" />
              <polyline points="7.5,1.5 10.5,1.5 10.5,4.5" />
              <line x1="5.2" y1="6.8" x2="10.5" y2="1.5" />
            </svg>
          </button>
          {/* 不用 disabled（Chromium 对 disabled 元素不触发 title 提示）：
              无会话时点击为空操作，守卫写在 onClick 内 */}
          <button
            className="w-6 h-6 flex items-center justify-center rounded text-nexus-error/80 hover:text-nexus-error hover:bg-nexus-error/10"
            title="停止 AI 会话"
            onClick={() => { if (runningHere || starting) handleStop(); }}
          >
            <svg width="10" height="10" viewBox="0 0 10 10" fill="currentColor" aria-hidden>
              <rect x="1" y="1" width="8" height="8" rx="1" />
            </svg>
          </button>
          <button
            className="w-6 h-6 flex items-center justify-center rounded text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/60"
            title="关闭面板"
            onClick={handleHide}
          >
            <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.2">
              <line x1="1.5" y1="1.5" x2="10.5" y2="10.5" /><line x1="10.5" y1="1.5" x2="1.5" y2="10.5" />
            </svg>
          </button>
        </div>

        {/* ── 更新横幅（B 方案）──
            常驻红点已在头部更新按钮与项目服务区的 AI 开关上；这条横幅只在面板里
            给出可操作的升级入口。key=版本号：换新版会重新出现，用户点 × 只关本次 */}
        {showDshUpdateBanner && dshUpdateVersion && (
          <DshUpdateBanner
            key={dshUpdateVersion}
            version={dshUpdateVersion}
            current={dshUpdateCurrent}
            manual={dshUpdateSource === 'manual'}
            onView={() => setUpdateModalOpen(true)}
            onSkip={() => useDshUpdateStore.getState().skip(dshUpdateVersion)}
          />
        )}

        {/* ── 内容区 ──
             分支顺序即防闪烁策略：lastError → 会话内容 → 项目引导 → spinner。
             打开面板瞬间（ensure 未及置位）running/starting 均为 false——
             此时若按旧顺序会命中「未检测到 dsh」等引导分支闪一帧再跳 spinner，
             故一切「未就绪但有项目」的状态一律落 spinner。
             会话内容分支：原生 WebView 铺满整个槽位（slotRef）；未创建成功前
             显示 DOM 覆盖层（WebView 是原生层，一旦创建就盖在 DOM 之上） */}
        <div ref={slotRef} className="relative flex-1 min-h-0 overflow-hidden bg-nexus-editor">
          {runtimeBusy ? (
            <RuntimeProgressView progress={progress} steps={runtimeStatus?.steps ?? null} />
          ) : installing ? (
            <div className="h-full flex flex-col items-center justify-center gap-3 text-nexus-muted">
              <div className="w-5 h-5 border-2 border-nexus-accent/30 border-t-nexus-accent rounded-full animate-spin" />
              <p className="text-[12px] select-none">正在安装 / 更新 dsh…（需联网，约 1~2 分钟）</p>
            </div>
          ) : lastError ? (
            <AiErrorCard
              error={lastError}
              status={runtimeStatus}
              busy={runtimeBusy}
              onInstallRuntime={() => void handleInstallRuntime()}
              onReinstallRuntime={() => void handleInstallRuntime()}
              onClearManual={() => void handleClearManual()}
              onRetry={handleRefresh}
            />
          ) : showFrame ? (
            <>
              {wvError ? (
                <PanelMessage
                  title="AI 会话加载失败"
                  detail={wvError}
                  action={<RetryButton onClick={handleRefresh}>重试</RetryButton>}
                />
              ) : !wvReady && (
                <div className="absolute inset-0 flex flex-col items-center justify-center gap-3 text-nexus-muted pointer-events-none">
                  <div className="w-5 h-5 border-2 border-nexus-accent/30 border-t-nexus-accent rounded-full animate-spin" />
                  {/* 文案不随 starting 跳变：打开瞬间第一帧 starting 未置位，
                      与启动中显示同一句话，避免文字闪变 */}
                  <p className="text-[12px] select-none">正在启动 AI 会话…</p>
                </div>
              )}
            </>
          ) : cwd == null ? (
            <PanelMessage
              title="先打开一个项目"
              detail="AI 会话以项目目录为工作区，请先在左侧选择项目"
            />
          ) : (
            <div className="h-full flex flex-col items-center justify-center gap-3 text-nexus-muted">
              <div className="w-5 h-5 border-2 border-nexus-accent/30 border-t-nexus-accent rounded-full animate-spin" />
              <p className="text-[12px] select-none">正在启动 AI 会话…</p>
            </div>
          )}
        </div>
      </div>
    </div>
    {/* 「本轮注入」查看：与 AI 面板同层；Modal 会把原生子 WebView 暂时移出屏幕 */}
    <AiInjectionModal
      open={injectionOpen}
      projectId={projectId}
      onClose={() => setInjectionOpen(false)}
    />
    </>
  );
}

/** 面板消息区（错误/引导共用排版） */
function PanelMessage({
  title, detail, action,
}: {
  title: string;
  detail?: string;
  action?: React.ReactNode;
}) {
  return (
    <div className="h-full flex flex-col items-center justify-center gap-2 px-8 text-center">
      <span className="text-nexus-accent/70"><RobotIcon size={28} /></span>
      <p className="text-[13px] text-nexus-text font-medium">{title}</p>
      {detail && <p className="text-[11.5px] text-nexus-muted leading-relaxed break-all">{detail}</p>}
      {action && <div className="mt-1">{action}</div>}
    </div>
  );
}

/**
 * 运行时安装进度：**分步 + 当前步的实时字节数**。
 *
 * 为什么不能只放一个转圈：首次要下约 300MB，一个没有进度的 spinner 和"卡死"是分不出来的。
 * 步骤名由后端给（`AiRuntimeStatus.steps`，与它真正执行的顺序同源），界面不自己维护一份
 * ——两份字符串迟早对不上，对不上时用户看到的进度就是假的。拿不到步骤表时退化成
 * 单行实时文本（照样能看出在动）。
 */
function RuntimeProgressView({
  progress, steps,
}: {
  progress: RuntimeProgress | null;
  steps: string[] | null;
}) {
  const current = progress?.step_index ?? 0;
  return (
    <div className="h-full flex flex-col items-center justify-center gap-3 px-8">
      <p className="text-[12.5px] text-nexus-text">正在准备 AI 运行时</p>
      {steps ? (
        <ol className="w-full max-w-[300px] space-y-1.5">
          {steps.map((label, i) => {
            const done = i < current;
            const active = i === current;
            return (
              <li key={label} className="flex items-start gap-2 text-[11.5px] leading-snug">
                <span className={`mt-[3px] w-2 h-2 flex-shrink-0 rounded-full ${
                  done ? 'bg-emerald-500' : active ? 'bg-nexus-accent animate-pulse' : 'bg-nexus-border'
                }`} />
                <span className={done ? 'text-nexus-muted' : active ? 'text-nexus-text' : 'text-nexus-muted/60'}>
                  {label}
                </span>
              </li>
            );
          })}
        </ol>
      ) : null}
      {/* 实时子状态（"12.3 MB / 35.9 MB"）：这一行才是"它在动"的直接证据 */}
      <p className="text-[11px] text-nexus-muted tabular-nums select-none">
        {progress?.detail ?? '正在开始…'}
      </p>
      <p className="text-[11px] text-nexus-muted/70 leading-relaxed text-center max-w-[300px]">
        首次使用需下载约 300MB（装完占磁盘约 600MB），仅此一次。之后 AI 与你机器上的 Node 版本无关。
      </p>
    </div>
  );
}

function RetryButton({ onClick, children }: { onClick: () => void; children: React.ReactNode }) {
  return (
    <button
      className="px-3 py-1 text-[12px] bg-nexus-accent/15 text-nexus-accent rounded-md hover:bg-nexus-accent/25 transition-colors"
      onClick={onClick}
    >{children}</button>
  );
}

/**
 * 创建并定位子 WebView（以内容区 DOM 槽的真实矩形为准，与头部/分隔条无错位）；
 * 返回实例 + 铺位同步器 + 窗口事件监听（resize/moved/focus 三路触发重贴，
 * 低频路径走守卫版 relayout：最小化/无效矩形不写入，错位值进不来）。
 * WebView 对 dsh 是顶层导航，不受父页 CSP 帧策略约束，SameSite=Strict cookie 正常携带
 */
async function createEmbeddedWebview(
  url: string,
  slot: HTMLElement,
  projectCwd: string | null,
  resumeSession: boolean,
) {
  const appWindow = getCurrentWindow();
  const b = boundsFromSlot(slot);
  // 经 Rust 命令创建（带 initialization_script：dsh 页面焦点记忆/恢复脚本安装——
  // JS 侧 new Webview() 无注入脚本入口，原因与实现见 src-tauri/src/commands/ai.rs）
  const label = nextWvLabel();
  creatingLabel = label;
  let sync: BoundsSync | null = null;
  const unlistens: UnlistenFn[] = [];
  let focusTimer: ReturnType<typeof setTimeout> | null = null;
  try {
    await aiService.createPanelWebview({
      windowLabel: appWindow.label,
      label,
      url,
      x: b?.x ?? 0,
      y: b?.y ?? 0,
      width: b?.width ?? 1,
      height: b?.height ?? 1,
      projectCwd,
      resumeSession,
    });
    const wv = await Webview.getByLabel(label);
    if (!wv) throw new Error('AI 面板 WebView 创建后未找到实例');
    const createdSync = createBoundsSync(wv);
    sync = createdSync;
    // 三路事件都触发重贴：resize 覆盖窗口缩放/最小化恢复，moved 覆盖跨屏移动，
    // focus 兜底最小化恢复（部分 Windows 组合下恢复不派发 resize，仅焦点回归）。
    // 每路先等两帧让 DOM 布局跟随窗口变化；守卫版 relayout 无效矩形不写入
    let relayoutQueued = false;
    const relayoutNow = () => {
      // 审计：resize/move/focus 事件按帧派发，旧实现每个事件都排两帧 rAF + 一次
      // isMinimized IPC。已在队列里就忽略后续事件——执行时读到的仍是当时最新布局。
      if (relayoutQueued) return;
      relayoutQueued = true;
      requestAnimationFrame(() => {
        requestAnimationFrame(() => {
          relayoutQueued = false;
          // 收起/弹窗期间窗口恢复（睡眠唤醒、最小化恢复、切回）时，Windows/WebView2 可能
          // 把原生子 WebView 按旧矩形重新露出来；这里补一次移屏（幂等）。可见态才走正常重贴。
          // 只有当前「展示态」的实例才有资格重贴；池里停到屏外的旧项目页面一律保持移屏
          if (wvHidden || modalPause || activePanelLabel !== wv.label) { parkOffscreen(wv); return; }
          void guardedRelayout(createdSync, slot);
        });
      });
    };
    unlistens.push(await appWindow.onResized(relayoutNow));
    unlistens.push(await appWindow.onMoved(relayoutNow));
    // focus 恢复（true）与失去（false）都进来，guardedRelayout 内部守卫过滤无效写入。
    // 切回窗口时条件恢复 dsh 输入焦点（延迟等窗口焦点流转完成）：
    // - 保护：父页面最近 2 秒内有交互（用户正在主界面输入）→ 不抢焦点；
    // - 收起/弹窗期间 WebView 在屏外，抢焦点会把键盘交给不可见页面；
    // - 否则：调 Rust 命令对子 WebView 的 WebView2 控件窗口 SetFocus（正确语义的
    //   系统焦点交接，见 commands/ai.rs::ai_panel_focus——wry 的 set_focus 底层是
    //   MoveFocus，语义错误会破坏输入，刻意不用）+ 页面内 DOM 恢复脚本自动兜底
    const unFocus = await appWindow.onFocusChanged(({ payload: focused }) => {
      relayoutNow();
      if (!focused) return;
      if (focusTimer !== null) clearTimeout(focusTimer);
      focusTimer = setTimeout(() => {
        focusTimer = null;
        if (Date.now() - lastFocusCmdAt < 500) return; // 节流：防焦点流转链重复触发
        if (Date.now() - lastParentFocusAt < 2000) return; // 主界面刚被操作，不抢
        if (
          wvHidden || modalPause || createdSync.disposed
          || !useAiStore.getState().panelOpen || activePanelLabel !== wv.label
        ) return;
        lastFocusCmdAt = Date.now();
        // 只留控制台：焦点流转触发的自动行为（已节流 + 防抢），失败时面板只是没抢到焦点，
        // 弹 toast 会在切换窗口时反复打扰
        void aiService.focusPanel(appWindow.label, label).catch((e) => console.error('恢复 dsh 焦点失败:', e));
      }, 150);
    });
    // 定时器必须随监听一起释放：否则卸载/重建后它仍可能把焦点交给已销毁的 WebView
    unlistens.push(() => {
      if (focusTimer !== null) clearTimeout(focusTimer);
      focusTimer = null;
      unFocus();
    });
    return { wv, sync: createdSync, unlistens };
  } catch (e) {
    // 半成功：原生 WebView 可能已经 add_child，但后续 getAllWebviews/窗口监听失败。
    // 不清理会留在界面上盖住错误卡，且每次重试再叠一个。
    sync?.dispose();
    for (const un of unlistens) {
      try { un(); } catch { /* 监听已失效：清理阶段不抛 */ }
    }
    try {
      const created = await Webview.getByLabel(label);
      if (created) await closeQuietly(created);
    } catch (cleanupErr) {
      console.warn(`AI 面板 WebView(${label}) 创建失败后清理失败（可能残留原生控件）:`, cleanupErr);
    }
    throw e;
  } finally {
    if (creatingLabel === label) creatingLabel = null;
  }
}

/**
 * 守卫版重贴（窗口事件/低频路径）：窗口最小化中或槽位矩形无效（<40px，
 * 最小化过渡期 DOM 布局未就绪会读到 0）→ 跳过并稍后重试——绝不写坏矩形。
 * dispose 后短路（destroyWv 先 dispose，迟到的重试不会复活已关页面）
 */
async function guardedRelayout(sync: BoundsSync, slot: HTMLElement, retries = 4) {
  if (sync.disposed) return;
  if (modalPause) return; // 全局弹窗打开期间禁止重贴（WebView 应停留在屏外）
  if (wvHidden) return;   // 面板收起（显隐保留）期间禁止重贴（WebView 停留在屏外）
  const appWindow = getCurrentWindow();
  let minimized = false;
  try {
    minimized = await appWindow.isMinimized();
  } catch {
    /* 窗口已关闭等瞬态，按未最小化处理让下方 bounds 校验兜底 */
  }
  if (minimized) return;
  const b = boundsFromSlot(slot);
  if (b === null) {
    // 布局未就绪（恢复过渡/隐藏中）：稍后重试，不写入坏值
    if (retries > 0) {
      setTimeout(() => void guardedRelayout(sync, slot, retries - 1), 80);
    }
    return;
  }
  sync.apply(b);
}

/**
 * 读取内容区 DOM 槽的真实矩形（CSS 像素 = 逻辑像素），作为原生 WebView 的铺位。
 * 宽或高 < 40px 视为无效（面板收起/窗口最小化过渡期）→ null，调用方跳过写入
 */
function boundsFromSlot(slot: HTMLElement): Bounds | null {
  const r = slot.getBoundingClientRect();
  if (r.width < 40 || r.height < 40) return null;
  return {
    x: Math.round(r.left),
    y: Math.round(r.top),
    width: Math.round(r.width),
    height: Math.round(r.height),
  };
}
