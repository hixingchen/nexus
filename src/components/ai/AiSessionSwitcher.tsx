import { useEffect, useMemo, useRef, useState } from 'react';
import { useAiStore } from '../../stores/aiStore';
import { useUiStore } from '../../stores/uiStore';
import { cachedProjects, fetchProjects } from '../../hooks/useProjectList';
import {
  buildAiSessionEntries,
  type AiSessionEntry,
  type AiSessionStatus,
  type SessionProjectRef,
} from '../../utils/aiSessionEntries';

/**
 * 「AI 助手」头部行里的「切换 AI 会话」入口。
 *
 * 多项目会话池之后，可以同时有几个项目的 AI 开着，但面板只显示当前项目的那一个。
 * 这个入口列出「开着 AI 的项目」（在跑 / 启动中 / 启动失败 / 已停止可恢复），
 * 点一行 = 切到该项目并打开它的 AI 面板（走与左侧项目列表同一条选项目路径）。
 *
 * 为什么用下拉而不是横排 tab：面板最小宽 320px，头部已有标题/状态 + 6 个图标按钮；
 * 横排 chip 放不下 2-3 个带名字的项目。下拉只占一个小按钮，项目再多也装得下。
 *
 * 为什么打开时会把原生 WebView 移走（pushModal）：下拉浮层是 DOM，而 dsh 页面是
 * 原生子 WebView（z 序在 DOM 之上）；不挪走它，下拉会被盖住。与其它弹窗同一套机制。
 */

const STATUS_META: Record<AiSessionStatus, { label: string; dot: string; text: string }> = {
  running: { label: '会话中', dot: 'bg-emerald-500', text: 'text-emerald-500/90' },
  starting: { label: '启动中', dot: 'bg-amber-400 animate-pulse', text: 'text-amber-500/90' },
  error: { label: '启动失败', dot: 'bg-nexus-error', text: 'text-nexus-error/90' },
  stopped: { label: '已停止', dot: 'bg-nexus-muted/40', text: 'text-nexus-muted/80' },
};

interface AiSessionSwitcherProps {
  /** 当前项目 cwd（标「当前」用 prop 而非 store.currentCwd：切换那一拍 prop 才是最新的） */
  currentCwd: string | null;
  /** 选项目：与点击左侧项目列表同一条路径（MainLayout 的 selectedProject* state） */
  onSelectProject: (p: SessionProjectRef) => void;
}

export function AiSessionSwitcher({ currentCwd, onSelectProject }: AiSessionSwitcherProps) {
  const runtimes = useAiStore((s) => s.runtimes);
  const enabled = useAiStore((s) => s.enabled);
  const liveCwds = useAiStore((s) => s.liveCwds);
  const [projects, setProjects] = useState<SessionProjectRef[]>(() => cachedProjects());
  const [open, setOpen] = useState(false);
  const [anchor, setAnchor] = useState<{ top: number; right: number } | null>(null);
  const btnRef = useRef<HTMLButtonElement | null>(null);

  // 项目名/顺序来自项目列表（与左侧同一份数据）。挂载时刷新一次；失败沿用缓存，不打扰用户。
  useEffect(() => {
    let alive = true;
    void fetchProjects()
      .then((list) => { if (alive) setProjects(list); })
      .catch((e) => console.warn('切换 AI 会话：刷新项目列表失败:', e));
    return () => { alive = false; };
  }, []);

  const entries = useMemo(
    () => buildAiSessionEntries({ currentCwd, runtimes, enabled, liveCwds, projects }),
    [currentCwd, runtimes, enabled, liveCwds, projects],
  );
  const activeCount = entries.filter((e) => e.status === 'running' || e.status === 'starting').length;
  // 只有 1 个且就是当前项目时不占头部位置（正常单项目场景与之前一样）；
  // 有可切换的对象（≥2 个，或唯一的那个不是当前项目）才显示入口。
  const show = entries.length >= 2 || (entries.length === 1 && !entries[0].isCurrent);

  // 打开期间：登记为「有弹窗」→ AiPanel 把原生子 WebView 移出屏幕，下拉浮层才不被盖住；
  // Esc 关闭；窗口缩放/滚动导致锚点失效时直接关掉（不追着跑）。
  useEffect(() => {
    if (!open) return;
    useUiStore.getState().pushModal();
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return;
      e.stopPropagation();
      setOpen(false);
    };
    const onResize = () => setOpen(false);
    document.addEventListener('keydown', onKey, true);
    window.addEventListener('resize', onResize);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      window.removeEventListener('resize', onResize);
      useUiStore.getState().popModal();
    };
  }, [open]);

  // 开着的时候列表被清空/降到 1 个当前项目（例如会话全停）→ 自动收起
  useEffect(() => {
    if (open && !show) setOpen(false);
  }, [open, show]);

  const openPopover = () => {
    if (open) { setOpen(false); return; }
    const r = btnRef.current?.getBoundingClientRect();
    if (!r) return;
    setAnchor({ top: Math.round(r.bottom + 6), right: Math.max(8, Math.round(window.innerWidth - r.right)) });
    setOpen(true);
    // 打开这一刻向后端对齐一次列表（重载后没访问过的后台会话也能出现）
    void useAiStore.getState().refreshLiveSessions();
    void fetchProjects()
      .then((list) => setProjects(list))
      .catch((e) => console.warn('切换 AI 会话：刷新项目列表失败:', e));
  };

  const pick = (e: AiSessionEntry) => {
    setOpen(false);
    if (e.isCurrent) return;
    // 与「切到某项目再点它的机器人头」等价：先记「已启用 + 面板要打开」，
    // 随后的 switchProject 才会自动开面板并 ensureRunning（已停止的会被拉起）。
    useAiStore.getState().markAiOpen(e.cwd);
    onSelectProject({ id: e.id, name: e.name, path: e.path });
  };

  return (
    <>
      {show && (
        <button
          ref={btnRef}
          type="button"
          onClick={openPopover}
          className="h-6 px-1.5 flex items-center gap-1 flex-shrink-0 rounded text-[10.5px] leading-none text-nexus-text-muted hover:text-nexus-text hover:bg-nexus-hover/60"
          title="切换 AI 会话：查看哪些项目的 AI 开着，点击切换"
          aria-label="切换 AI 会话"
          aria-haspopup="listbox"
          aria-expanded={open}
        >
          {/* 叠层图标：表示这是「多个会话」 */}
          <svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.1" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
            <rect x="1.5" y="3.5" width="7" height="6.5" rx="1.2" />
            <path d="M3.8 3.5V2.6a1 1 0 0 1 1-1h4.7a1 1 0 0 1 1 1v4.7a1 1 0 0 1-1 1h-.8" />
          </svg>
          <span className="tabular-nums">{activeCount > 0 ? `${activeCount} 个会话` : `${entries.length} 个项目`}</span>
          <svg width="8" height="8" viewBox="0 0 8 8" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
            <polyline points="1.5,2.8 4,5.3 6.5,2.8" />
          </svg>
        </button>
      )}
      {open && anchor && (
        <>
          {/* 透明遮罩：点外面关闭（同时把键盘/鼠标事件挡住，避免点到后面的界面） */}
          <div
            className="fixed inset-0 z-[64]"
            onMouseDown={(e) => { e.preventDefault(); setOpen(false); }}
          />
          <div
            role="listbox"
            aria-label="AI 会话"
            className="fixed z-[66] w-[248px] rounded-lg border border-nexus-border bg-nexus-surface shadow-2xl overflow-hidden"
            style={{ top: anchor.top, right: anchor.right }}
          >
            <div className="px-3 pt-2 pb-1.5 text-[10.5px] text-nexus-muted select-none">
              切换 AI 会话
            </div>
            <div className="pb-1">
              {entries.map((e) => {
                const meta = STATUS_META[e.status];
                return (
                  <button
                    key={e.id}
                    type="button"
                    role="option"
                    aria-selected={e.isCurrent}
                    onClick={() => pick(e)}
                    className={`w-full flex items-center gap-2 px-3 h-8 text-left ${
                      e.isCurrent ? 'bg-nexus-hover/40' : 'hover:bg-nexus-hover/60'
                    }`}
                    title={e.path}
                  >
                    <span className={`w-1.5 h-1.5 rounded-full flex-shrink-0 ${meta.dot}`} />
                    <span
                      className={`flex-1 min-w-0 truncate text-[12px] ${
                        e.status === 'stopped' ? 'text-nexus-muted' : 'text-nexus-text'
                      }`}
                    >
                      {e.name}
                    </span>
                    <span className={`text-[10.5px] flex-shrink-0 ${meta.text}`}>{meta.label}</span>
                    {e.isCurrent && (
                      <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" className="text-nexus-accent flex-shrink-0" aria-hidden>
                        <polyline points="1.8,5.2 4.2,7.6 8.3,2.6" />
                      </svg>
                    )}
                  </button>
                );
              })}
            </div>
            <div className="px-3 py-1.5 border-t border-nexus-border text-[10.5px] text-nexus-muted/80 select-none">
              点一行切到该项目并打开 AI 面板
            </div>
          </div>
        </>
      )}
    </>
  );
}
