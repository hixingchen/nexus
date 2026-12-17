import { useState, useEffect, useRef, useCallback } from 'react';
import { createPortal } from 'react-dom';
import { Modal } from '../ui/Modal';
import { showNotification } from '../ui/Toast';
import { SvgIcon } from '../ui/SvgIcon';
import { getIconSvg } from '../file-tree/FileIcons';
import { useEditorStore, selectMdPreviewOnActiveTab, switchToTab, saveActiveFile, reloadTab } from '../../stores/editor';
import { isMarkdownFile } from '../../utils/markdown';
import { useContextMenuPosition } from '../../hooks/useContextMenuPosition';
import { useClickOutside } from '../../hooks/useClickOutside';
import { ContextMenuItem } from '../ui/ContextMenu';
import { getExtension } from '../../utils/path';
import type { FileTab } from '../../types/editor';

export function EditorTabs() {
  const tabs = useEditorStore(s => s.tabs);
  const activeTabId = useEditorStore(s => s.activeTabId);
  const dirtyIds = useEditorStore(s => s.dirtyIds);
  const mdPreview = useEditorStore(selectMdPreviewOnActiveTab);
  const toggleMdPreview = useEditorStore(s => s.toggleMdPreview);
  const closeTab = useEditorStore(s => s.closeTab);
  const closeTabs = useEditorStore(s => s.closeTabs);
  const activeTab = tabs.find(t => t.id === activeTabId) ?? null;
  /** 当前标签是 md：只有它才有「源码 / 预览」这个开关 */
  const activeIsMd = !!activeTab && isMarkdownFile(activeTab.path);
  /** 单标签关闭确认（未保存） */
  const [confirmTarget, setConfirmTarget] = useState<FileTab | null>(null);
  /** 右键菜单 */
  const [tabMenu, setTabMenu] = useState<{ x: number; y: number; tab: FileTab } | null>(null);
  /** 批量关闭确认（含未保存标签时） */
  const [confirmMany, setConfirmMany] = useState<{ title: string; ids: string[]; note: string } | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  /** 标签右键菜单位置（实测尺寸后夹进内容区，见 useContextMenuPosition） */
  const tabMenuPos = useContextMenuPosition(menuRef, tabMenu);
  /** 标签滚动区（超出宽度时出现左右滚动按钮） */
  const tabsScrollRef = useRef<HTMLDivElement | null>(null);
  /** 横向滚动处理的 rAF 合帧句柄（见 onTabsScroll） */
  const scrollRafRef = useRef<number | null>(null);
  /** 内容溢出（标题栏容不下标签）→ 显示滚动按钮；常驻不随滚动位置消失 */
  const [showScrollBtns, setShowScrollBtns] = useState(false);
  /** 是否已滚到边界（到边界时按钮禁用置灰，但不消失） */
  const [canScrollLeft, setCanScrollLeft] = useState(false);
  const [canScrollRight, setCanScrollRight] = useState(false);

  // 激活标签自动滚动到可见区域：标签超出宽度横向滚动时，切标签/打开文件后自动滚过去
  // （scrollIntoView inline:'nearest' 仅在不可见时才滚动最小距离，可见时无动作）
  useEffect(() => {
    if (!activeTabId) return;
    document.querySelector(`[data-tab-id="${activeTabId}"]`)?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }, [activeTabId]);

  // 滚动按钮状态：内容溢出才显示按钮（常驻，不随滚动位置消失）；
  // 滚到边界时对应按钮禁用置灰（-1 容差防小数误差）
  const updateScrollButtons = useCallback(() => {
    const el = tabsScrollRef.current;
    if (!el) return;
    const overflow = el.scrollWidth > el.clientWidth + 1;
    setShowScrollBtns(overflow);
    setCanScrollLeft(el.scrollLeft > 0);
    setCanScrollRight(el.scrollLeft < el.scrollWidth - el.clientWidth - 1);
  }, []);

  // 标签增减 / 容器宽度变化（窗口缩放、侧栏开关）时重新判断溢出
  useEffect(() => {
    updateScrollButtons();
    const el = tabsScrollRef.current;
    if (!el) return;
    const ro = new ResizeObserver(updateScrollButtons);
    ro.observe(el);
    return () => { ro.disconnect(); if (scrollRafRef.current !== null) cancelAnimationFrame(scrollRafRef.current); };
  }, [updateScrollButtons]);

  /**
   * 滚动处理：rAF 合帧。
   * scroll 事件的派发频率与合成帧挂钩（横滚时每秒可达上百次），而每次都要读
   * scrollWidth/clientWidth/scrollLeft（强制布局）并触发 3 次 setState——
   * 一帧最多算一次即可（与 ResizablePanel/SearchResultPanel 的拖拽合帧同策略）。
   */
  const onTabsScroll = useCallback(() => {
    if (scrollRafRef.current !== null) return;
    scrollRafRef.current = requestAnimationFrame(() => {
      scrollRafRef.current = null;
      updateScrollButtons();
    });
  }, [updateScrollButtons]);

  /** 滚动按钮：每次滚 300px（约一个半标签宽），平滑滚动 */
  const scrollTabs = (dir: 1 | -1) => {
    tabsScrollRef.current?.scrollBy({ left: dir * 300, behavior: 'smooth' });
  };

  // 右键菜单：点击外部关闭（菜单内不关，否则菜单项点击失效）
  useClickOutside(menuRef, () => setTabMenu(null));

  // 单标签关闭：未保存先弹确认
  const handleCloseClick = (e: React.MouseEvent, tab: FileTab) => {
    e.stopPropagation();
    if (dirtyIds.includes(tab.id)) setConfirmTarget(tab);
    else closeTab(tab.id);
  };

  // 批量关闭请求：含未保存标签时先弹确认，否则直接关
  const requestCloseMany = (title: string, ids: string[], dirtyCount: number) => {
    setTabMenu(null);
    if (ids.length === 0) return;
    if (dirtyCount > 0) {
      setConfirmMany({ title, ids, note: `其中 ${dirtyCount} 个文件有未保存的更改，关闭后更改将丢失。` });
    } else {
      closeTabs(ids);
    }
  };

  // ── 右键菜单操作 ──
  const handleMenuClose = (tab: FileTab) => {
    setTabMenu(null);
    if (dirtyIds.includes(tab.id)) setConfirmTarget(tab);
    else closeTab(tab.id);
  };
  const handleMenuCloseOthers = (tab: FileTab) => {
    const others = tabs.filter(t => t.id !== tab.id);
    requestCloseMany('关闭其他标签', others.map(t => t.id), others.filter(t => dirtyIds.includes(t.id)).length);
  };
  const handleMenuCloseRight = (tab: FileTab) => {
    const idx = tabs.findIndex(t => t.id === tab.id);
    if (idx === -1) return;
    const right = tabs.slice(idx + 1);
    requestCloseMany('关闭右侧标签', right.map(t => t.id), right.filter(t => dirtyIds.includes(t.id)).length);
  };
  const handleMenuCloseLeft = (tab: FileTab) => {
    const idx = tabs.findIndex(t => t.id === tab.id);
    if (idx <= 0) return;
    const left = tabs.slice(0, idx);
    requestCloseMany('关闭左侧标签', left.map(t => t.id), left.filter(t => dirtyIds.includes(t.id)).length);
  };
  const handleMenuCloseAll = () => {
    requestCloseMany('关闭所有标签', tabs.map(t => t.id), dirtyIds.length);
  };
  const handleMenuCloseSaved = () => {
    setTabMenu(null);
    closeTabs(tabs.filter(t => !dirtyIds.includes(t.id)).map(t => t.id));
  };

  if (tabs.length === 0) return null;

  const lastTabId = tabs[tabs.length - 1].id;

  /**
   * 标签键盘切换（审计）：此前标签是 div + onClick，键盘能 Tab 到关闭按钮却无法激活标签。
   * roving tabindex + 左右箭头/Home/End 切换（激活跟随焦点），Enter/Space 激活当前。
   */
  const onTabKeyDown = (e: React.KeyboardEvent<HTMLDivElement>, tabId: string) => {
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      switchToTab(tabId);
      return;
    }
    if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) return;
    e.preventDefault();
    const list = tabsScrollRef.current?.querySelectorAll<HTMLElement>('[role="tab"]');
    if (!list || list.length === 0) return;
    const arr = Array.from(list);
    const cur = arr.findIndex(el => el.dataset.tabId === tabId);
    const next = e.key === 'Home' ? 0
      : e.key === 'End' ? arr.length - 1
      : e.key === 'ArrowRight' ? (cur + 1) % arr.length
      : (cur - 1 + arr.length) % arr.length;
    const el = arr[next];
    el?.focus();
    const id = el?.dataset.tabId;
    if (id) switchToTab(id);
  };

  return (
    <>
      <div className="flex bg-nexus-surface border-b border-nexus-border">
        {/* 标签滚动区（仅标签内容滚动，右侧按钮固定不随滚动） */}
        <div
          ref={tabsScrollRef}
          className="flex flex-1 overflow-x-auto"
          onScroll={onTabsScroll}
          role="tablist"
          aria-label="打开的文件标签"
        >
          {tabs.map(tab => {
          const isActive = activeTabId === tab.id;
          const isDirty = dirtyIds.includes(tab.id);
          // 不传 lower：扩展名原样交给 getIconSvg（它内部自行小写化），保持原行为
          const ext = getExtension(tab.name);

          return (
            <div
              key={tab.id}
              data-tab-id={tab.id}
              role="tab"
              aria-selected={isActive}
              tabIndex={isActive ? 0 : -1}
              onKeyDown={(e) => onTabKeyDown(e, tab.id)}
              className={`group relative flex items-center gap-1.5 pl-3 pr-2 h-[34px] cursor-pointer border-r border-nexus-border flex-shrink-0 transition-colors ${
                isActive
                  ? 'bg-nexus-bg text-nexus-text'
                  : 'text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/40'
              }`}
              onClick={() => switchToTab(tab.id)}
              onAuxClick={(e) => { if (e.button === 1) { e.preventDefault(); handleCloseClick(e, tab); } }}
              onContextMenu={(e) => { e.preventDefault(); setTabMenu({ x: e.clientX, y: e.clientY, tab }); }}
              title={tab.path}
            >
              {/* 激活标签顶部指示条 */}
              {isActive && <span className="absolute left-0 right-0 top-0 h-[2px] bg-nexus-accent" />}

              {/* 文件类型图标 */}
              <SvgIcon
                svg={getIconSvg(ext)}
                className="flex-shrink-0"
                style={{ width: 14, height: 14 }}
              />

              {/* 标题宽度自适应文件名（短名窄、长名最多 140px 截断）；
                  配合 flex-shrink-0 标签不随数量收缩，超宽走横向滚动按钮 */}
              <span className="truncate max-w-[140px] text-[12.5px]">{tab.name}</span>

              {/* 未保存圆点（hover 时变为关闭按钮） */}
              {isDirty && (
                <span
                  className="w-[8px] h-[8px] rounded-full bg-nexus-accent flex-shrink-0 group-hover:hidden transition-opacity"
                  title="未保存"
                />
              )}
              <button
                className={`flex-shrink-0 w-[18px] h-[18px] flex items-center justify-center rounded-full hover:bg-nexus-error/10 text-nexus-muted hover:text-nexus-error transition-all ${
                  isActive ? 'opacity-100' : 'opacity-0 group-hover:opacity-100 focus-visible:opacity-100'
                }`}
                onClick={(e) => handleCloseClick(e, tab)}
                title={isDirty ? '关闭（未保存的更改将丢失）' : '关闭（或中键点击标签）'}
              >
                <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round">
                  <line x1="2" y1="2" x2="8" y2="8" /><line x1="8" y1="2" x2="2" y2="8" />
                </svg>
              </button>
            </div>
          );
        })}
        </div>

        {/* 左右滚动按钮：并排在右侧（保存按钮之前）；内容溢出才显示，常驻不随滚动位置消失，
            滚到边界时对应按钮禁用置灰 */}
        {showScrollBtns && (
          <>
            <button
              className="flex-shrink-0 w-[26px] flex items-center justify-center text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/50 transition-colors disabled:opacity-40 disabled:hover:bg-transparent disabled:hover:text-nexus-muted"
              title="向左滚动标签"
              disabled={!canScrollLeft}
              onClick={() => scrollTabs(-1)}
            >
              <svg width="12" height="12" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
                <polyline points="6,1 2,5 6,9" />
              </svg>
            </button>
            <button
              className="flex-shrink-0 w-[26px] flex items-center justify-center text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/50 transition-colors disabled:opacity-40 disabled:hover:bg-transparent disabled:hover:text-nexus-muted"
              title="向右滚动标签"
              disabled={!canScrollRight}
              onClick={() => scrollTabs(1)}
            >
              <svg width="12" height="12" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
                <polyline points="4,1 8,5 4,9" />
              </svg>
            </button>
          </>
        )}
        {/* 右侧：Markdown 预览开关 + 保存（保存固定最右，标签滚动不覆盖） */}
        <div className="flex items-center gap-0.5 px-2 flex-shrink-0">
          {activeIsMd && (
            <button
              className={`p-1 rounded transition-colors ${
                mdPreview
                  ? 'text-nexus-accent bg-nexus-accent/10'
                  : 'text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover'
              }`}
              title={mdPreview ? '切回源码编辑' : '预览渲染效果（只读）'}
              onClick={toggleMdPreview}
            >
              {/* 眼睛图标：填充=正在预览 */}
              <svg width="13" height="13" viewBox="0 0 12 12" fill={mdPreview ? 'currentColor' : 'none'}
                stroke="currentColor" strokeWidth="1.2" strokeLinejoin="round">
                <path d="M1 6s2-3.5 5-3.5S11 6 11 6s-2 3.5-5 3.5S1 6 1 6z"/>
                <circle cx="6" cy="6" r="1.6" fill={mdPreview ? '#2f343e' : 'none'}/>
              </svg>
            </button>
          )}
          <button
            className="p-1 rounded text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover disabled:opacity-40 disabled:hover:bg-transparent disabled:hover:text-nexus-muted transition-colors"
            title={activeTab?.readonly ? (activeTab.readonlyReason ?? '文件过大，仅支持查看') : '保存当前文件（Ctrl+S）'}
            disabled={dirtyIds.length === 0 || !!activeTab?.readonly}
            onClick={() => { void saveActiveFile(); }}
          >
            <svg width="13" height="13" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.2">
              <path d="M1.5 1.5h6.5l2.5 2.5v6.5h-9v-9z"/>
              <path d="M3.5 1.5v3h4v-3"/>
              <path d="M3.5 10.5V7h5v3.5"/>
            </svg>
          </button>
        </div>
      </div>

      {/* 标签右键菜单：关闭功能 */}
      {tabMenu && createPortal(
        <div
          ref={menuRef}
          // z-[200] 刻意高于其它右键菜单（z-[70]）与弹窗（z-[65]/[80]）：
          // 菜单从编辑器标签展开，必须盖住 CodeMirror 的高层级浮层（补全/tooltip）
          className="fixed z-[200] w-[170px] bg-nexus-surface border border-nexus-border/60 rounded-lg shadow-2xl overflow-hidden"
          style={tabMenuPos}
        >
          {/* 在目录树中定位（主操作，独立一组） */}
          <div className="py-1.5 px-1.5">
            <ContextMenuItem
              // 色调 muted：图标恒静默。原实现按钮上没有 group 标记，图标自带的
              // group-hover: 从未生效（原语保留这段死类、同样不加 group）
              tone="muted"
              icon={<svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round">
                <path d="M10 6a4 4 0 11-1.3-2.95"/><path d="M10 1.6V4.2H7.4"/>
              </svg>}
              label="从磁盘重新加载"
              // 只读标签（图片/hex/jar/超大文件/有损编码）没有"保存冲突"可言，重载也无内容可换
              disabled={tabMenu.tab.readonly}
              onClick={() => { void reloadTab(tabMenu.tab.id); setTabMenu(null); }}
            />
            <ContextMenuItem
              tone="muted"
              icon={<svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinejoin="round">
                <path d="M6 1.5a4 4 0 00-4 4c0 2.8 4 5.5 4 5.5s4-2.7 4-5.5a4 4 0 00-4-4z"/>
                <circle cx="6" cy="5.4" r="1.4"/>
              </svg>}
              label="在目录树中定位"
              onClick={() => {
                useEditorStore.getState().requestReveal(tabMenu.tab.path);
                setTabMenu(null);
                // 目录树可能未挂载（服务行折叠/项目列表折叠）——短暂等待后未被
                // 任何 FileTree 命中则提示，避免"点了没反应"
                const st = useEditorStore.getState();
                const seq = st.revealSeq;
                window.setTimeout(() => {
                  const now = useEditorStore.getState();
                  if (now.revealConsumedSeq < seq) {
                    showNotification({
                      title: '未定位到文件',
                      // 两处都能定位到它：所属服务的目录树，或项目自己的目录树（后者覆盖
                      // 不属于任何服务的文件）。只说"展开对应服务"会让人在服务里白找
                      description: '所属目录树未展开，请先在左侧展开对应服务或「项目目录」再试',
                    });
                  }
                }, 400);
              }}
            />
          </div>

          {/* 关闭功能组。恒可用的两行显式传 disabled={false}：原 menuItemCls 里带禁用样式，
              传了才保留同组的观感（false 不渲染 disabled 属性，行为不变） */}
          <div className="border-t border-nexus-border/30 py-1.5 px-1.5">
            <ContextMenuItem label="关闭" disabled={false} onClick={() => handleMenuClose(tabMenu.tab)} />
            <ContextMenuItem label="关闭其他" disabled={tabs.length <= 1} onClick={() => handleMenuCloseOthers(tabMenu.tab)} />
            <ContextMenuItem label="关闭右侧" disabled={lastTabId === tabMenu.tab.id} onClick={() => handleMenuCloseRight(tabMenu.tab)} />
            <ContextMenuItem label="关闭左侧" disabled={tabs[0].id === tabMenu.tab.id} onClick={() => handleMenuCloseLeft(tabMenu.tab)} />
          </div>
          <div className="border-t border-nexus-border/30 py-1.5 px-1.5">
            <ContextMenuItem label="关闭已保存" disabled={!tabs.some(t => !dirtyIds.includes(t.id))} onClick={handleMenuCloseSaved} />
            <ContextMenuItem label="关闭所有" disabled={false} onClick={handleMenuCloseAll} />
          </div>
        </div>,
        document.body,
      )}

      {/* 关闭未保存标签确认 */}
      <Modal open={!!confirmTarget} title="未保存的更改" onClose={() => setConfirmTarget(null)}>
        <div className="space-y-4">
          <p className="text-[13px] text-nexus-text">
            文件 <span className="text-nexus-warning font-medium">「{confirmTarget?.name}」</span> 有未保存的更改，确定要关闭吗？
          </p>
          <p className="text-[12px] text-nexus-muted">关闭后将丢失未保存的修改。</p>
          <div className="flex items-center justify-end gap-2">
            <button
              className="px-4 py-1.5 text-[12px] text-nexus-text-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
              onClick={() => setConfirmTarget(null)}
            >取消</button>
            <button
              className="px-5 py-1.5 text-[13px] bg-nexus-error text-white rounded hover:bg-nexus-error/80"
              onClick={() => { if (confirmTarget) closeTab(confirmTarget.id); setConfirmTarget(null); }}
            >放弃更改并关闭</button>
          </div>
        </div>
      </Modal>

      {/* 批量关闭确认（含未保存标签） */}
      <Modal open={!!confirmMany} title={confirmMany?.title ?? ''} onClose={() => setConfirmMany(null)}>
        <div className="space-y-4">
          <p className="text-[13px] text-nexus-text">{confirmMany?.note}</p>
          <p className="text-[12px] text-nexus-muted">此操作不可撤销。</p>
          <div className="flex items-center justify-end gap-2">
            <button
              className="px-4 py-1.5 text-[12px] text-nexus-text-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
              onClick={() => setConfirmMany(null)}
            >取消</button>
            <button
              className="px-5 py-1.5 text-[13px] bg-nexus-error text-white rounded hover:bg-nexus-error/80"
              onClick={() => { if (confirmMany) closeTabs(confirmMany.ids); setConfirmMany(null); }}
            >确认关闭</button>
          </div>
        </div>
      </Modal>
    </>
  );
}
