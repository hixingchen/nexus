import { useEffect, useLayoutEffect, useMemo, useRef, useState, useCallback, memo, type MouseEvent } from 'react';
import { open as openUrl } from '@tauri-apps/plugin-shell';
import { useVirtualizer } from '@tanstack/react-virtual';
import { retainLogViewer, useLogStore } from '../../stores/logStore';
import { useRunningStore } from '../../stores/runningStore';
import { LAYOUT_KEYS, useLayoutStore } from '../../stores/layoutStore';
import { useUiStore } from '../../stores/uiStore';
import { useCtrlWheelFontSize } from '../../hooks/useCtrlWheelFontSize';
import { parseEditorFontSize } from '../../utils/editorFont';
import { logService } from '../../services/logService';
import { renderLine } from '../../utils/logFormatter';
import { createLogSearchCache, filterLogLinesIncremental } from '../../utils/logSearch';
import { filterLogsBySeverity, type LogSeverityFilter } from '../../utils/logFilter';
import { SelectMenu } from '../ui/SelectMenu';
import { isSubmitEnter } from '../../utils/keyboard';
import { isStickToBottom } from '../../utils/logFollow';
import { failureDetail, failureLabel } from '../../utils/serviceFailure';
import { reportError } from '../../utils/error';
import type { ServiceLogLine } from '../../services/logService';
import type { FailedService } from '../../services/service';

interface LogViewerProps {
  serviceKey: string;
  serviceName?: string;
  fill?: boolean;
  onClose?: () => void;
  /**
   * 无条件按 1 秒轮询日志文件。
   *
   * 默认只在 `isRunning && isBootRunning` 时轮询（日志事件只覆盖 Nexus 自己拉起的进程，
   * boot 服务的文件在跑时也值得跟随）。从设置页打开 boot 日志时，running store 可能
   * 因启动器失联而没有这个服务，但文件仍可读——此时用这个开关强制跟随。
   */
  forcePoll?: boolean;
  /** 覆盖“运行中”判定：boot 服务在 runner 失联时仍可能活着，头部不应显示“未运行” */
  runningOverride?: boolean;
}

/** 空数组常量（避免选择器每次返回新引用导致无谓重渲染） */
const EMPTY_LINES: ServiceLogLine[] = [];

/** 当前缓冲里的最大行号（空快照是否过期的判据） */
const maxLogSeq = (lines: ServiceLogLine[]) => lines.reduce((m, l) => Math.max(m, l.seq ?? 0), 0);

/**
 * 日志正文相对「文本字号」的偏移（px）：正文比代码视图小 1px。
 *
 * 这个 13/14 的关系是**改动前就有的观感**（容器上写的是 `text-[13px]`），保留它，
 * 没动过设置的用户看到的日志和以前一模一样。
 */
const LOG_TEXT_SIZE_OFFSET = 1;

/** leading-relaxed 的比值（行高 = 字号 × 1.625） */
const LINE_HEIGHT_RATIO = 1.625;

/**
 * 行高估算值：只用于**尚未被测量过**的行，真实行高由 ResizeObserver 实测回填
 * （长行换行会更高）。
 *
 * 为什么从写死的 21 改成按字号算：这个值决定滚动条长度与「跳到某一行」的落点，
 * 字号一变它就不准了（21 是 13px × 1.625 的旧值）。字号改变时还必须清掉实测缓存，
 * 见下面那个 `virtualizer.measure()` 的 effect。
 */
function estimateRowHeight(textSize: number): number {
  return Math.round((textSize - LOG_TEXT_SIZE_OFFSET) * LINE_HEIGHT_RATIO);
}

/** 视口外预渲染行数：滚动留白兜底，同时限定「拖拽改宽时必须重新断行的行数」 */
const OVERSCAN = 12;
/** 日志上下内边距（交给 virtualizer 的 paddingStart/End，贴底计算与真实滚动高度同一口径） */
const PAD_Y = 12;
/** 搜索输入防抖间隔 */
const SEARCH_DEBOUNCE_MS = 200;

/** 级别过滤选项（顺序即下拉展示顺序） */
const SEVERITY_OPTIONS: ReadonlyArray<{ value: LogSeverityFilter; label: string }> = [
  { value: 'all', label: '全部' },
  { value: 'error', label: '只看错误' },
  { value: 'warn', label: '警告及以上' },
];

/**
 * 服务日志面板：虚拟滚动渲染（只挂载视口内约 30~50 行）。
 * 数据侧仍是「最多 2000 行」的滑动窗口，DOM 侧不再与之等量——
 * 日志再多也不会让拖拽分隔条时逐帧重排上千行文本（原实现为整块 <pre> innerHTML，
 * 宽度一变就要重新断行 2000 行，是拖拽卡顿的主因）。
 */
export function LogViewer({ serviceKey, serviceName: serviceNameProp, fill, onClose, forcePoll, runningOverride }: LogViewerProps) {
  const scrollRef = useRef<HTMLDivElement>(null);
  // Ctrl+滚轮调文本字号：日志正文与行高估算都跟着同一个设置走
  useCtrlWheelFontSize(scrollRef);
  const searchRef = useRef<HTMLInputElement>(null);
  /** 暂停开始时的累计新增行数（差值 = 暂停期间新增 N 行） */
  const baseAddedRef = useRef(0);
  /**
   * 是否处于「贴底跟随」。由滚动事件维护（见 handleScroll），**不在贴底 effect 里现算**。
   *
   * 为什么不能现算：贴底 effect 跑在 DOM 已经长高之后，量到的 distance 里含这一批新增的高度。
   * 一批超过容差（两行就够）就被误判成"用户在翻历史"→ 不贴底；而误判不会自愈
   * （distance 只增不减），跟随从此静默停止——面板上没有任何提示（实测：5 行/批即断，
   * 且未满 2000 行滑窗时常住）。
   */
  const stickRef = useRef(true);

  const [paused, setPaused] = useState(false);
  const [searchTerm, setSearchTerm] = useState('');
  const [searchIdx, setSearchIdx] = useState(0);
  /** 级别过滤放全局 store：切换服务会重挂载本组件，局部状态会被重置 */
  const severityFilter = useUiStore(s => s.logSeverityFilter);
  const setSeverityFilter = useUiStore(s => s.setLogSeverityFilter);
  /** 1 秒轮询在途保护：慢盘/大文件时上一发未回不再叠下一发 */
  const pollInFlightRef = useRef(false);

  // 双数据源：跟随显示最新 2000 行；暂停显示暂停视图（快照，满 2000 后冻结）
  const followLines = useLogStore((s) => s.logs[serviceKey]) ?? EMPTY_LINES;
  const pausedLines = useLogStore((s) => s.pausedLogs[serviceKey]) ?? EMPTY_LINES;
  const lines = paused ? pausedLines : followLines;
  const version = useLogStore((s) => s.version[serviceKey]) ?? 0;

  // 暂停开始时记录累计新增行数基准，差值 = 暂停期间新增 N 行（精确计数，\r 刷新帧不计）
  const totalAdded = useLogStore(s => s.totalAdded[serviceKey]) ?? 0;
  useEffect(() => {
    if (paused) {
      baseAddedRef.current = useLogStore.getState().totalAdded[serviceKey] ?? 0;
    }
  }, [paused, serviceKey]);
  const newSincePause = paused ? Math.max(0, totalAdded - baseAddedRef.current) : 0;

  // ── 运行状态 ──────────────────────────────────────────────

  const storeRunning = useRunningStore(s => s.running.some(r => r.service_id === serviceKey));
  /** 设置页拉起的 boot 日志：runner 失联时 running store 里没有它，由调用方直接给结论 */
  const isRunning = runningOverride ?? storeRunning;
  /** 开机启动器拉起的服务：没有 service-log-batch 事件，日志靠增量轮询文件 */
  const isBootRunning = useRunningStore(s => s.running.some(
    r => r.service_id === serviceKey && r.source === 'boot',
  ));
  // 失败信息（null = 没失败）。面板头部由此显示"已失败 · 退出码 1"——
  // 用户是**从红色的失败卡片点进来**看原因的，头部不能报"未运行"（更早还报的是绿点）
  const failure = useRunningStore(s => s.failed.find(f => f.service_id === serviceKey) ?? null);
  // 以后端缓冲为权威同步日志：
  // - 空快照（正常停止已清空）→ 清本地缓存，避免展示已清空的旧日志（含失败日志）
  // - 非空快照（崩溃保留 / 运行中）→ 覆盖本地缓存（后端保证先写缓冲再 emit，快照不丢行）
  /** 快照请求代际：卸载/切服务后晚到的空快照不能把新日志清掉 */
  const syncSeqRef = useRef(0);
  const syncLogsFromBackend = useCallback(async (resetAdded = true) => {
    const reqSeq = ++syncSeqRef.current;
    // 请求发出时的本地最大 seq：空快照返回时若本地已有更新的行，说明期间来了实时日志，
    // 这份空快照已经过期（典型：停止服务时恰好有一批行还在路上）。
    const seqAtStart = maxLogSeq(useLogStore.getState().logs[serviceKey] ?? EMPTY_LINES);
    try {
      const snapshot = await logService.getServiceLogs(serviceKey);
      if (reqSeq !== syncSeqRef.current) return;
      if (snapshot.length === 0) {
        if (maxLogSeq(useLogStore.getState().logs[serviceKey] ?? EMPTY_LINES) > seqAtStart) return;
        useLogStore.getState().clearLogs(serviceKey);
      } else {
        useLogStore.getState().setLogs(serviceKey, snapshot, { resetAdded });
      }
    } catch (e) {
      // 只留控制台：同步在轮询/状态切换时反复发生，弹 toast 会刷屏；
      // 失败只影响这一次快照合并，下一次同步会自愈
      console.error('同步服务日志失败:', serviceKey, e);
    }
  }, [serviceKey]);

  // 运行中 → 已停止（崩溃/秒退/手动停止）：同步后端日志——
  // 崩溃时快照含退出码行（system），正常停止时后端已清空、同步清本地缓存
  const prevRunningRef = useRef(isRunning);
  useEffect(() => {
    const was = prevRunningRef.current;
    prevRunningRef.current = isRunning;
    if (was && !isRunning) {
      syncLogsFromBackend();
    }
  }, [isRunning, serviceKey, syncLogsFromBackend]);

  // 开机启动器拉起的服务不经过 service-log-batch（它不在 Nexus 进程表里），
  // 面板打开期间轮询日志文件尾部；setLogs 按快照整份替换，不会重复。
  // 审计：每轮要读盘/解码 ≤2MB 并重建 2000 行，1s 一轮的浪费明显 → 放宽到 2s。
  // （要更快可改后端增量尾读；当前先降频率。）
  useEffect(() => {
    if (!forcePoll && (!isRunning || !isBootRunning)) return;
    const timer = setInterval(() => {
      if (pollInFlightRef.current) return;
      pollInFlightRef.current = true;
      // 轮询不是“新会话初始快照”：不重置暂停期间的“新增 N 行”计数
      void syncLogsFromBackend(false).finally(() => { pollInFlightRef.current = false; });
    }, 2000);
    return () => clearInterval(timer);
  }, [isRunning, isBootRunning, forcePoll, syncLogsFromBackend]);

  // ── 搜索 ──────────────────────────────────────────────────

  // 输入防抖：逐字输入不触发全量匹配
  const [debouncedTerm, setDebouncedTerm] = useState('');
  useEffect(() => {
    const t = setTimeout(() => setDebouncedTerm(searchTerm), SEARCH_DEBOUNCE_MS);
    return () => clearTimeout(t);
  }, [searchTerm]);

  // 搜索态渲染匹配行（虚拟滚动下无需再截断尾部：任意匹配都可达、可定位）
  const searchActive = debouncedTerm.trim().length > 0;
  /** 先按级别过滤（堆栈续行随所属主行保留），再在结果上做搜索 */
  const severity = useMemo(
    () => filterLogsBySeverity(lines, severityFilter),
    [lines, severityFilter],
  );
  /** 增量匹配缓存：只测新行，搜索词不变时不再每 50ms 重扫 2000 行文本 */
  const searchCacheRef = useRef(createLogSearchCache());
  const rows = useMemo(() => {
    if (!searchActive) return severity.rows;
    return filterLogLinesIncremental(severity.rows, debouncedTerm, searchCacheRef.current);
  }, [severity, searchActive, debouncedTerm]);
  const searchMatches = searchActive ? rows.length : 0;
  /** 传给行组件的搜索词：非搜索态为空串（与旧的整块渲染同口径） */
  const rowTerm = searchActive ? debouncedTerm : '';
  /** 过滤/搜索后为空时给明确说明，而不是一块空白 */
  const emptyHint = rows.length > 0
    ? null
    : severityFilter === 'error'
      ? '没有匹配的错误日志'
      : severityFilter === 'warn'
        ? '没有匹配的警告及以上日志'
        : searchActive
          ? '没有匹配的日志'
          : null;

  // ── 虚拟列表 ──────────────────────────────────────────────

  /**
   * 文本字号（设置 > 编辑器）：日志正文跟着它走（比代码视图小 1px）。
   *
   * 这里订阅 store 而不是读一次：改字号时**行高会变**，而虚拟列表按行高算滚动条长度与
   * "跳到某一行"的落点——所以字号变化必须同时做两件事：换掉估算值（下面 `estimateSize`），
   * 以及清掉实测缓存（再下面那个 `virtualizer.measure()` 的 effect）。
   */
  const textSize = useLayoutStore((s) => parseEditorFontSize(s.values?.[LAYOUT_KEYS.editorFontSize]));

  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => estimateRowHeight(textSize),
    // 用日志行号而不是数组下标做 key：2000 行滑窗满后每来一批，所有下标对应的行对象都会
    // 前移；index key 会让每一行都被当成新行，memo 失效、可见行全部重新 renderLine。
    // 本地服务日志的 seq 单调且稳定；boot 日志快照会重编号，退化回下标行为，但不会更差。
    getItemKey: (index) => rows[index]?.seq ?? index,
    overscan: OVERSCAN,
    // 贴底语义：行高实测值变化（长行换行 / 拖拽改宽）时按总高差补偿滚动位置，
    // 保证「始终看着最新一行」不被重排或窗口滑动打断
    anchorTo: 'end',
    paddingStart: PAD_Y,
    paddingEnd: PAD_Y,
  });
  const virtualItems = virtualizer.getVirtualItems();

  // 登记“本服务有打开着的日志面板”：MainLayout 的全局监听只把已打开服务的行写入 store。
  // 未打开的服务靠打开时的 get_service_logs 快照补齐；引用计数支持同一服务多面板。
  useEffect(() => retainLogViewer(serviceKey), [serviceKey]);

  // 切换服务：清空行高实测缓存（缓存以索引为键，会被新服务的行错误复用）并回到顶部；
  // 声明在贴底 effect 之前——layout effect 按声明顺序执行，先归零再贴底，最终落在最新一行
  useLayoutEffect(() => {
    virtualizer.measure();
    virtualizer.scrollToOffset(0);
    // 打开/切换服务 = 明确要停在最新一行：旧判据在这里失效（`distanceToBottom` 会是整份日志的长度，
    // 长于视口的日志会被判成"用户在翻历史"，于是落在最旧的第 1 行）
    stickRef.current = true;
    // 切换服务：清理上个服务的暂停状态
    useLogStore.getState().resumeLogs(serviceKey);
    // 打开面板：无条件以后端缓冲为准同步（后端清空过则本地缓存一并清掉）
    syncLogsFromBackend();
    // 依赖即触发源：只列真正需要重跑的项（syncLogsFromBackend 是 store 的稳定动作，不入依赖）
  }, [serviceKey, syncLogsFromBackend]);

  // 卸载/切服务时清理暂停视图，并让在途快照响应失效（否则晚到的空快照会清掉新日志）
  useEffect(() => () => {
    useLogStore.getState().resumeLogs(serviceKey);
    syncSeqRef.current++;
  }, [serviceKey]);

  /**
   * 字号变化：清掉行高实测缓存，让所有行按新字号重新测量。
   *
   * 为什么必须（光换 `estimateSize` 不够）：估算值只管**还没测量过**的行，而这里几乎每一行
   * 都已经被 ResizeObserver 量过并存进缓存——不清缓存的话，滚动条长度与"跳到第 N 行"的落点
   * 会继续按旧字号的实测值算，字号越大偏得越多。做法与上面"切换服务"那一处完全一致
   * （那里清缓存是因为缓存以索引为键，会被新服务的行错误复用）。
   *
   * `anchorTo: 'end'` 会在重测后按总高差补偿滚动位置，所以"正在看最新一行"不会被打断。
   */
  useLayoutEffect(() => {
    virtualizer.measure();
    // 依赖即触发源：只有字号变化需要重测。`virtualizer` 是跨渲染稳定的实例（上面那两处
    // 刻意不列它），这里列上是因为 lint 的 exhaustive-deps 会为"用了却不列"记一条告警，
    // 而本仓库的门禁是"≤6 条存量告警"——新增一条就红。列一个稳定引用不会带来多余的重跑。
  }, [textSize, virtualizer]);

  // 跟随模式：每次数据更新后贴底（等价旧实现的 scrollTop = scrollHeight）。
  // 用 layout effect 让新行与目标滚动位置同帧提交，避免先看到旧位置再跳到底部；
  // 暂停 / 搜索态不贴底（与旧实现一致：暂停冻结视图、搜索时定位由 goMatch 接管）。
  //
  // 判据取 `stickRef`（滚动那一刻算出来的），不在这里量滚动位置——见 stickRef 的说明。
  // 这样"用户在翻历史"能挡住贴底（原实现每个刷新周期 20 次/秒无条件 scrollToEnd），
  // 而一批新增多少行都不影响判据本身。
  useLayoutEffect(() => {
    if (paused || searchActive || !stickRef.current) return;
    virtualizer.scrollToEnd();
    // 依赖即触发源：新行/暂停/搜索状态变化时才重贴底；virtualizer 实例跨渲染稳定，不入依赖
  }, [version, rows.length, paused, searchActive]);

  /** 重判是否贴底。只在用户滚动（或程序贴底后的那次滚动）时取一次快照 */
  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    // 程序贴底也会触发滚动事件 → 在底部 → 判据保持 true，不会自己把自己关掉
    stickRef.current = isStickToBottom({
      scrollHeight: el.scrollHeight,
      scrollTop: el.scrollTop,
      clientHeight: el.clientHeight,
    });
  }, []);

  /**
   * 日志里的 URL 点击（事件委托挂在滚动容器上）。
   *
   * 行内容是 dangerouslySetInnerHTML 生成的，且虚拟滚动会反复挂载/卸载行——
   * 给每个链接单独绑 handler 既慢、也会在重渲染后丢，所以统一委托到容器。
   */
  const handleLogClick = useCallback((e: MouseEvent<HTMLDivElement>) => {
    const target = e.target;
    if (!(target instanceof Element)) return;
    const link = target.closest('[data-nexus-url]');
    if (!link) return;
    // 拖选文本后松手也会触发 click：有选区时不打开，避免"本来想复制却弹出浏览器"
    if (window.getSelection()?.toString()) return;
    const url = link.getAttribute('data-nexus-url');
    if (!url) return;
    e.preventDefault();
    // 交给系统浏览器（应用内导航守卫也会拦截，这里是同一口径）
    void openUrl(url).catch((err) => reportError('打开链接失败', err));
  }, []);

  // ── 暂停 ──────────────────────────────────────────────────
  // 暂停 = 快照当前跟随数据源为暂停视图（独立数据源，满 2000 行后冻结，不会再滚动）；
  // 恢复 = 丢弃暂停视图，切回跟随数据源（其始终维护最新 2000 行）

  const handlePause = useCallback(() => {
    const next = !paused;
    // 恢复跟随 = 用户明确要回到最新一行：无条件贴底一次。
    // 少了这句，暂停期间上翻看历史后点「跟随」，按钮承诺的"恢复自动滚动到最新日志"不生效——
    // `paused` 变 false 触发的贴底 effect 会被"你已经不在底部"的判据挡掉，面板停在旧位置却显示跟随中
    if (!next) stickRef.current = true;
    setPaused(next);
    if (next) {
      useLogStore.getState().pauseLogs(serviceKey);
    } else {
      useLogStore.getState().resumeLogs(serviceKey);
    }
  }, [paused, serviceKey]);

  // ── 搜索导航 ──────────────────────────────────────────────

  const goMatch = useCallback((dir: 1 | -1) => {
    if (rows.length === 0) return;
    const next = ((searchIdx + dir) % rows.length + rows.length) % rows.length;
    setSearchIdx(next);
    // 目标行滚到视口中央（虚拟列表任意行都可达，不再受渲染截断限制）
    virtualizer.scrollToIndex(next, { align: 'center' });
  }, [searchIdx, rows.length, virtualizer]);

  // ── 快捷键 ────────────────────────────────────────────────

  /**
   * Esc 关闭用的最新回调。
   *
   * 监听只挂一次（挂载/卸载各一次），不能闭包住首次渲染的 `onClose`——它每次渲染都是
   * 新的箭头函数；即便它内部只是 `setViewingLog(null)`，也该按"用当下这个"来写。
   */
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key === 'f') {
        e.preventDefault();
        setTimeout(() => searchRef.current?.focus(), 50);
      }
      if (e.key !== 'Escape') return;
      // 搜索框里的 Esc 只退出输入（与改动前一致）；再按一次才是关面板
      if (document.activeElement === searchRef.current) {
        searchRef.current?.blur();
        return;
      }
      // 弹窗/输入表单里的 Esc 不是"关日志"：弹窗优先、输入优先（编辑面板可叠在日志上）
      if (useUiStore.getState().modalCount > 0) return;
      const t = e.target;
      if (t instanceof HTMLElement
        && (t.isContentEditable || t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT')) return;
      // Esc 是日志面板除 ✕ 之外的**第二出口**：✕ 被通知/原生层挡住、或头部被滚出视区时，
      // 键盘仍能把面板关掉（README 也承诺了"Esc 关闭面板"）
      onCloseRef.current?.();
    };
    document.addEventListener('keydown', handler);
    return () => document.removeEventListener('keydown', handler);
  }, []);

  // serviceKey 为 service_id（UUID），显示名由父组件传入；split(':') 仅作兼容兜底
  const serviceName = serviceNameProp ?? serviceKey.split(':').pop() ?? serviceKey;

  return (
    <div className={`flex flex-col ${fill ? 'h-full' : ''}`}>
      <LogHeader
        serviceName={serviceName}
        lineCount={lines.length}
        isRunning={isRunning}
        failure={failure}
        onClose={onClose}
        searchTerm={searchTerm}
        setSearchTerm={setSearchTerm}
        setSearchIdx={setSearchIdx}
        searchRef={searchRef}
        searchActive={searchActive}
        searchMatches={searchMatches}
        searchIdx={searchIdx}
        onGoMatch={goMatch}
        severityFilter={severityFilter}
        onSeverityFilterChange={(mode) => {
          setSeverityFilter(mode);
          setSearchIdx(0);
        }}
        errorCount={severity.errorCount}
        warnCount={severity.warnCount}
        continuationCount={severity.continuationCount}
        paused={paused}
        onPause={handlePause}
        newSincePause={newSincePause}
        onClear={() => {
          useLogStore.getState().clearLogs(serviceKey);
          virtualizer.measure(); // 清空行高实测缓存：重新运行后索引 0..N 的行与旧日志无关
        }}
      />

      {/* 文本样式（字体/字号/行高/换行）放在滚动容器上由行继承，与旧 <pre> 的表现一致；
          行高由 `estimateRowHeight` 按同一个字号算（ESTIMATED_ROW_H 那个写死的 21 已随字号
          设置改成派生值），改动这里需同步那里的 LINE_HEIGHT_RATIO */}
      <div ref={scrollRef} onScroll={handleScroll} onClick={handleLogClick}
        className={`overflow-auto bg-[#0d1117] font-mono text-[length:calc(var(--nexus-text-size)-1px)] leading-relaxed text-[#c9d1d9]/80 whitespace-pre-wrap break-all px-4 ${fill ? 'flex-1' : ''}`}
        style={fill ? undefined : { maxHeight: '220px' }}>
        {emptyHint ? (
          <div className="px-4 py-6 text-[12px] text-[#8b949e]">{emptyHint}</div>
        ) : (
          <div style={{ height: virtualizer.getTotalSize(), position: 'relative' }}>
            {virtualItems.map(vi => {
              const line = rows[vi.index];
              if (!line) return null;
              return (
                <div
                  key={vi.key}
                  data-index={vi.index}
                  ref={virtualizer.measureElement}
                  className="absolute left-0 top-0 w-full"
                  style={{ transform: `translateY(${vi.start}px)` }}
                >
                  <LogRow line={line} searchTerm={rowTerm} />
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}

// ── 行渲染 ────────────────────────────────────────────────

/**
 * 单行日志（与原 innerHTML 渲染同一套结构与样式：时间戳 span + renderLine 着色）。
 * memo：滚动、拖拽、窗口滑动都不重建行 DOM，只有该行内容或搜索词变化才重渲染
 */
const LogRow = memo(function LogRow({ line, searchTerm }: { line: ServiceLogLine; searchTerm: string }) {
  const cls = line.stream === 'system'
    ? 'log-line log-line-system'
    : line.stream === 'file'
      ? 'log-line log-line-file'
      : 'log-line';
  return (
    <div
      className={cls}
      dangerouslySetInnerHTML={{ __html: `<span class="log-ts">${fmtTime(line.timestamp)}</span>${renderLine(line.text, searchTerm)}` }}
    />
  );
});

/** 时间戳显示为本地 HH:MM:SS */
function fmtTime(ts: string): string {
  if (!ts) return '';
  const d = new Date(ts);
  if (isNaN(d.getTime())) return '';
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const ss = String(d.getSeconds()).padStart(2, '0');
  return `${hh}:${mm}:${ss}`;
}

// ── 头部组件 ──────────────────────────────────────────────

function LogHeader({
  serviceName, lineCount, isRunning, failure, onClose,
  searchTerm, setSearchTerm, setSearchIdx, searchRef,
  searchActive, searchMatches, searchIdx, onGoMatch,
  severityFilter, onSeverityFilterChange, errorCount, warnCount, continuationCount,
  paused, onPause, onClear, newSincePause,
}: {
  serviceName: string;
  lineCount: number;
  isRunning: boolean;
  /** 该服务的失败信息（null = 没失败）：状态点与标签据此显示"已失败 · 退出码 N" */
  failure: FailedService | null;
  onClose?: () => void;
  searchTerm: string;
  setSearchTerm: (s: string) => void;
  setSearchIdx: (fn: (prev: number) => number) => void;
  searchRef: React.RefObject<HTMLInputElement | null>;
  searchActive: boolean;
  searchMatches: number;
  searchIdx: number;
  onGoMatch: (dir: 1 | -1) => void;
  severityFilter: LogSeverityFilter;
  onSeverityFilterChange: (mode: LogSeverityFilter) => void;
  errorCount: number;
  warnCount: number;
  continuationCount: number;
  paused: boolean;
  onPause: () => void;
  onClear: () => void;
  newSincePause: number;
}) {
  /** 「清空」的两步确认（UX-19）：第一次点只是把按钮换成确认条，可取消 */
  const [confirmClear, setConfirmClear] = useState(false);
  return (
    /* 头部**允许换行**：窗口窄时（AI 面板 + 服务列同时展开，主区只剩几百像素）
       右侧的查找/暂停/清空原本全是 flex-shrink-0，会被裁到容器外面——截图里
       「清空这 N 行？确认清空」只露出半截就是这条路径。现在信息区留在第一行，
       操作组作为一个整体在放不下时换到第二行右对齐，所有按钮都保持可点。 */
    <div className="flex-shrink-0 flex flex-wrap items-center min-h-12 px-4 py-1.5 border-b border-[#30363d] bg-[#161b22] gap-x-3 gap-y-1.5 select-none">
      {onClose && (
        <button aria-label="关闭日志面板"
          className="h-7 w-7 flex items-center justify-center rounded-lg text-[#8b949e] hover:text-[#c9d1d9] hover:bg-white/5 transition-colors flex-shrink-0"
          onClick={onClose}>
          <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round"><path d="M4 4l8 8M12 4l-8 8"/></svg>
        </button>
      )}
      {/* 状态点：与服务卡片同一套语义色（绿=运行中/红=意外失败/灰=未运行）。
          原实现是硬编码绿点——从红色的失败卡片点进来看原因，头部却点着一颗绿点 */}
      <span className={`w-[7px] h-[7px] rounded-full flex-shrink-0 ${
        isRunning ? 'bg-nexus-success' : failure ? 'bg-nexus-error' : 'bg-nexus-muted/40'
      }`}/>
      <span className="text-[13px] text-[#c9d1d9] font-medium truncate min-w-0">{serviceName}</span>
      {/* 状态标签：运行中 / 已失败（退出码） / 未运行。
          文案与卡片徽章同源（utils/serviceFailure），两处必须说同一件事 */}
      <span
        className={`text-[11px] px-1.5 py-0.5 rounded-md border flex-shrink-0 ${
          isRunning
            ? 'bg-nexus-success/15 text-nexus-success border-nexus-success/30'
            : failure
              ? 'bg-nexus-error/15 text-nexus-error border-nexus-error/30'
              : 'bg-[#8b949e]/10 text-[#8b949e] border-[#30363d]'
        }`}
        title={failure ? failureDetail(failure) : undefined}
      >
        {isRunning ? '运行中' : failure ? failureLabel(failure) : '未运行'}
      </span>
      <span className="text-[12px] text-[#8b949e] flex-shrink-0" title="当前行数（只保留最新 2000 行）">
        {lineCount.toLocaleString()} 行
      </span>

      {/* 操作组：整体右对齐（ml-auto）；放不下时作为一个整体换到下一行，
          组内再放不下（查找框 + 匹配数 + 三个按钮）时还可以继续换行 */}
      <div className="ml-auto flex flex-wrap items-center justify-end gap-x-3 gap-y-1.5 min-w-0">
        <SelectMenu
          ariaLabel="按日志级别过滤"
          title="只看错误 / 警告及以上（堆栈续行会跟着保留）"
          value={severityFilter}
          options={SEVERITY_OPTIONS}
          onChange={onSeverityFilterChange}
          className="h-[30px] px-2.5 rounded-lg text-[11px] bg-[#0d1117] border border-[#30363d] text-[#c9d1d9] outline-none hover:border-[#58a6ff]/60 focus:border-[#58a6ff] aria-expanded:border-[#58a6ff] flex-shrink-0"
        />
        {severityFilter !== 'all' && (
          <span
            className="text-[11px] text-[#8b949e] tabular-nums flex-shrink-0"
            title="按级别过滤后的行数（搜索前）；续行是随主行保留的堆栈/多行消息"
          >
            {severityFilter === 'error'
              ? `错误 ${errorCount}`
              : `错误 ${errorCount} · 警告 ${warnCount}`}
            {continuationCount > 0 ? ` · 续行 ${continuationCount}` : ''}
          </span>
        )}
        <div className="flex items-center gap-1.5 bg-[#0d1117] rounded-lg px-2.5 h-[30px] border border-[#30363d] focus-within:border-[#58a6ff] transition-colors">
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="#8b949e" strokeWidth="1.5"><circle cx="6.5" cy="6.5" r="4.5"/><path d="M10 10l4 4"/></svg>
          <input ref={searchRef as React.Ref<HTMLInputElement>}
            // UX-11：placeholder 输入后即消失，读屏与"回头再看"都需要一个常驻的无障碍名
            aria-label="查找日志"
            className="w-[130px] bg-transparent text-[12px] text-[#c9d1d9] outline-none placeholder:text-[#484f58] font-mono"
            placeholder="查找…" value={searchTerm}
            onChange={e => { setSearchTerm(e.target.value); setSearchIdx(() => 0); }}
            onKeyDown={e => { if (isSubmitEnter(e)) { e.preventDefault(); onGoMatch(e.shiftKey ? -1 : 1); } }}/>
          {searchActive && (
            <>
              <span className="text-[11px] text-[#8b949e] font-mono tabular-nums w-[32px] text-right">{searchMatches > 0 ? `${Math.min(searchIdx + 1, searchMatches)}/${searchMatches}` : '0/0'}</span>
              {/* UX-11：按钮里只有一个三角符号，读屏念不出它是干什么的 */}
              <button className="text-[#8b949e] hover:text-[#c9d1d9] text-[10px]" aria-label="上一个匹配（Shift+Enter）" onClick={() => onGoMatch(-1)}>▲</button>
              <button className="text-[#8b949e] hover:text-[#c9d1d9] text-[10px]" aria-label="下一个匹配（Enter）" onClick={() => onGoMatch(1)}>▼</button>
            </>
          )}
        </div>

        <button onClick={onPause}
          className={`h-[30px] px-2.5 flex items-center gap-1 rounded-lg text-[11px] border transition-colors flex-shrink-0 ${
            paused ? 'border-[#30363d] text-[#8b949e] hover:text-[#c9d1d9] hover:bg-white/5'
                   : 'border-[#d29922]/30 text-[#d29922] bg-[#d29922]/10 hover:bg-[#d29922]/20'}`}
          title={paused ? `恢复自动滚动到最新日志${newSincePause > 0 ? `（暂停期间新增 ${newSincePause} 行）` : ''}` : '暂停自动滚动（方便回溯查看）'}>
          {paused ? `跟随${newSincePause > 0 ? ` (${newSincePause})` : ''}` : '暂停'}
        </button>

        {/* 清空是**不可撤销**的破坏性动作，而失败服务的日志正是排查崩溃的唯一证据（UX-19）：
            改成两步确认，并把"要清掉几行"写出来。就地两步而不是弹窗——这里是常驻工具栏，
            弹窗打断更重，而两步同样可取消 */}
        {confirmClear ? (
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1 flex-shrink-0">
            {/* 问句不拆行：空间不够时让按钮换到下一行，而不是把"清空这 5 行？"断成两截 */}
            <span className="text-[11px] text-nexus-error whitespace-nowrap">清空这 {lineCount} 行？</span>
            <button
              className="h-[30px] px-2.5 rounded-lg text-[11px] border border-nexus-error/40 text-nexus-error bg-nexus-error/10 hover:bg-nexus-error/20 transition-colors flex-shrink-0"
              onClick={() => { setConfirmClear(false); onClear(); }}
            >确认清空</button>
            <button
              className="h-[30px] px-2.5 rounded-lg text-[11px] border border-[#30363d] text-[#8b949e] hover:text-[#c9d1d9] hover:bg-white/5 transition-colors flex-shrink-0"
              onClick={() => setConfirmClear(false)}
            >取消</button>
          </div>
        ) : (
          <button className="h-[30px] px-2.5 flex items-center gap-1 rounded-lg text-[11px] border border-[#30363d] text-[#8b949e] hover:text-[#c9d1d9] hover:bg-white/5 transition-colors flex-shrink-0"
            title="清空日志缓冲（不可撤销；失败服务的日志是排查崩溃的唯一证据）"
            onClick={() => setConfirmClear(true)}>
            <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round"><path d="M2 4h12M5.3 4V2.7c0-.4.3-.7.7-.7h4c.4 0 .7.3.7.7V4M6.7 7v5M9.3 7v5M3.3 4l.7 9.3c0 .4.3.7.7.7h6.6c.4 0 .7-.3.7-.7L12.7 4"/></svg>清空
          </button>
        )}
      </div>
    </div>
  );
}
