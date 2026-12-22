import { useState, useEffect, useCallback, useMemo, useRef, memo } from 'react';
import { showNotification } from '../ui/Toast';
import { useEditorStore, loadAndOpenFile, parseJarVirtualPath } from '../../stores/editor';
import { useSearchModalStore } from '../../stores/searchModal';
import { useFileTreeStore } from '../../stores/fileTreeStore';
import { pasteInto } from '../../stores/pasteActions';
import { listJar, type JarEntryInfo } from '../../services/editor';
import {
  listDirectory, copyFilesToClipboard, openInExplorer, deletePath,
  createFile, createDir, renamePath,
} from '../../services/system';
import { reportError } from '../../utils/error';
import { FolderClosed, FolderOpen, getIconSvg } from './FileIcons';
import { Chevron } from '../ui/Chevron';
import { SvgIcon } from '../ui/SvgIcon';
import { ContextMenu, ContextMenuItem } from '../ui/ContextMenu';
import { Modal } from '../ui/Modal';
import { getDirColorClass } from '../../utils/fileColors';
import { getExtension, parentDir } from '../../utils/path';
import { remapPath, tabsUnderPath } from '../../utils/editorTabs';
import { NameEntryModal } from './NameEntryModal';
import { copyText } from '../../utils/clipboard';
import { pickRevealTarget, REVEAL_PRIORITY, type RevealTarget } from '../../utils/fileTree';
import { subscribeTreeDir } from '../../services/treeWatch';
import type { FileEntry } from '../../types/file';

/**
 * 当前**挂载中**的树（项目目录树 + 各已展开的服务树）。定位时用它挑"最具体的那棵"。
 *
 * 为什么用模块级数组而不是 store：只有 FileTree 自己需要它，且读它的时机固定
 * （`revealSeq` 变化触发的那次渲染）——不需要订阅语义，多一层 store 只是多一层间接。
 * 数量很小（同时在展开状态的树通常 1~3 棵）。
 */
const mountedTrees: RevealTarget[] = [];

const INDENT_STEP = 14;
const BASE_PADDING = 18;

/**
 * 焦点在本棵树的**可见行**之间移动（UX-7），返回是否真的移动了。
 *
 * 为什么直接查 DOM 而不是自己维护一张"可见行"表：行的 DOM 顺序就是视觉顺序（展开的子级
 * 紧跟在本行之后），`[role="treeitem"]` 又只落在行上——`querySelectorAll` 拿到的就是
 * 键盘该走的那一串，不必让每个节点都订阅整棵树的展开状态（那正是 PERF-18 要避免的）。
 * 用 `closest('[role="tree"]')` 限定在本棵树内：页面上同时挂着项目树与多棵服务树。
 */
function focusRowStep(row: HTMLElement, step: 1 | -1): boolean {
  const tree = row.closest('[role="tree"]');
  if (!tree) return false;
  const rows = Array.from(tree.querySelectorAll<HTMLElement>('[role="treeitem"]'));
  const next = rows[rows.indexOf(row) + step];
  if (!next) return false;
  next.focus();
  return true;
}

/** 粘贴图标：目录行「粘贴到此处」与文件行「粘贴到同级」是同一个动作的两个落点，共用一枚 */
const PASTE_ICON = (
  <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
    <rect x="2" y="1.2" width="6" height="7.6" rx="0.8"/>
    <path d="M4.5 2.7h1"/>
    <path d="M5 4.5v3M3.7 6.2 5 7.5l1.3-1.3"/>
  </svg>
);

/**
 * 删除图标：路径数据抄自 `ProjectContextMenu` 的「删除项目」——同一动作在两处要长得一样。
 *
 * 为什么是抄而不是 import：图标在本仓库一律是文件内的常量（启动/停止那两个在项目菜单与
 * 服务菜单里也各留一份），不为一个图标破这个例。代价是改一处要记得改另一处。
 */
const TRASH_ICON = (
  <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
    <path d="M2.5 3h5M3.5 3V2a.5.5 0 01.5-.5h2a.5.5 0 01.5.5v1M4 4.5v3M6 4.5v3M3 3l.5 6a1 1 0 001 .5h3a1 1 0 001-.5L9 3" />
  </svg>
);

/** 新建文件：页面 + 加号 */
const NEW_FILE_ICON = (
  <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
    <path d="M2.5 1.2h3.8l1.7 1.7v3.4M2.5 1.2a.5.5 0 00-.5.5v6.6a.5.5 0 00.5.5h2.2"/>
    <path d="M7.5 6v3M6 7.5h3"/>
  </svg>
);

/** 新建文件夹：文件夹 + 加号 */
const NEW_FOLDER_ICON = (
  <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
    <path d="M1.3 3h2.2l.9-1.2h4.3a.5.5 0 01.5.5v2"/>
    <path d="M1.3 3v5a.5.5 0 00.5.5h3.2"/>
    <path d="M7.5 6v3M6 7.5h3"/>
  </svg>
);

/** 重命名：铅笔 */
const RENAME_ICON = (
  <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
    <path d="M6.6 1.7l1.7 1.7-4.8 4.8-2.2.5.5-2.2z"/>
    <path d="M5.8 2.5l1.7 1.7"/>
  </svg>
);
/** 目录展开时初始渲染条数，超出后显示"加载更多" */
const INITIAL_RENDER_LIMIT = 200;

/**
 * 目录列表是否与上一次相同（只比树行真正用来渲染的字段）。
 *
 * 实时刷新会在文件保存时被触发；`list_directory` 返回的 `size` 变了但名字/类型没变。
 * 如果照样 setState，整棵已展开子树（Entry 是 memo 的）都会白重渲染。这里忽略 size：
 * 列表没变就返回旧数组引用 → React bail out，不刷新任何行。
 */
function sameDirEntries(a: FileEntry[], b: FileEntry[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (!x || !y || x.path !== y.path || x.name !== y.name || x.is_dir !== y.is_dir) return false;
  }
  return true;
}

/* ---- 根目录列表缓存 ---- */

/**
 * 根目录列表的模块级缓存（同 `cachedProjects` / `cachedIndex` 的口径）。
 *
 * 为什么需要：卡片展开时，项目树/服务树是**随展开条件挂载**的。每次重新展开，
 * `FileTree` 的 `entries` 都从 `[]` 起步，而 `list_directory` 是异步 IPC——
 * 这段时间界面上先渲染的是「空目录」（80px 高的空态），数据回来后被真正的树顶掉。
 * 实测（无头 Edge + 150ms 延迟的 mock）「项目目录」展开会先闪 165ms 的空态，
 * 随后一帧内从 165px 撑到 1048px——用户看到的就是"展开时闪一下"。
 *
 * 缓存只服务**首帧**：命中时挂载即渲染上次的列表（同时照常 `loadRoot()` 刷新），
 * 所以重新展开是"立刻有内容、随后静默更新"，既没有空态闪烁、也没有陈旧数据常驻。
 * 写入只发生在 `loadRoot()` 成功后，文件系统的新增/删除会在下一次刷新时覆盖它。
 *
 * 必须有上限：跨组件卸载活到进程结束，一个 2 万条的根目录不能乘以所有项目/服务。
 * 按插入顺序淘汰最旧的（Map 保持插入顺序），根数量与条目总数两道限制取更严者。
 */
const ROOT_CACHE_MAX_ROOTS = 16;
const ROOT_CACHE_MAX_ENTRIES = 20_000;
const rootEntriesCache = new Map<string, FileEntry[]>();

function cacheRootEntries(root: string, entries: FileEntry[]) {
  // 重新写入的键移到队尾（"刚用过"的最后淘汰）
  rootEntriesCache.delete(root);
  rootEntriesCache.set(root, entries);
  while (rootEntriesCache.size > ROOT_CACHE_MAX_ROOTS) {
    const oldest = rootEntriesCache.keys().next();
    if (oldest.done) break;
    rootEntriesCache.delete(oldest.value);
  }
  let total = 0;
  for (const list of rootEntriesCache.values()) total += list.length;
  while (total > ROOT_CACHE_MAX_ENTRIES) {
    const oldest = rootEntriesCache.keys().next();
    if (oldest.done) break;
    total -= rootEntriesCache.get(oldest.value)?.length ?? 0;
    rootEntriesCache.delete(oldest.value);
  }
}

/* ---- jar 虚拟节点（树内展开 jar 条目） ---- */

/**
 * jar 内目录节点的预构建子树缓存：合成目录路径（以 / 结尾）→ 子节点列表。
 *
 * **必须有上限**：这是模块级 Map，跨组件卸载活到进程结束。一个 3 万条目的 fat jar
 * 会产生数千个目录键，反复浏览不同的 jar 时只增不减（真实内存泄漏）。
 * 按插入顺序淘汰最旧的键（Map 保持插入顺序），上限远大于"同时展开的目录数"。
 * 淘汰后若用户再展开该目录，展开逻辑会重新列出承载它的 jar 并重建缓存（见 Entry 展开分支）。
 */
const JAR_TREE_CACHE_MAX = 512;
const jarTreeCache = new Map<string, FileEntry[]>();

function jarTreeCacheSet(key: string, value: FileEntry[]) {
  // 重新写入的键要移到队尾，否则"刚用过"的目录会被优先淘汰
  jarTreeCache.delete(key);
  jarTreeCache.set(key, value);
  while (jarTreeCache.size > JAR_TREE_CACHE_MAX) {
    const oldest = jarTreeCache.keys().next();
    if (oldest.done) break;
    jarTreeCache.delete(oldest.value);
  }
}

/** 路径段树节点 */
interface JarTreeNode {
  entry?: JarEntryInfo;
  children?: Map<string, JarTreeNode>;
}

/** jar 条目扁平列表 → 目录树 FileEntry（目录在前、名称排序；目录子树写入缓存供懒展开） */
function buildJarTree(realPath: string, nested: string[], entries: JarEntryInfo[]): FileEntry[] {
  const root = new Map<string, JarTreeNode>();
  for (const e of entries) {
    const segs = e.name.split('/');
    let node = root;
    for (let i = 0; i < segs.length - 1; i++) {
      let child = node.get(segs[i]);
      if (!child || !child.children) {
        child = { children: new Map() };
        node.set(segs[i], child);
      }
      node = child.children!;
    }
    node.set(segs[segs.length - 1], { entry: e });
  }

  const base = `jar://${realPath}!/${nested.map(n => `${n}!/`).join('')}`;
  const walk = (map: Map<string, JarTreeNode>, dirPath: string): FileEntry[] => {
    const dirs: FileEntry[] = [];
    const files: FileEntry[] = [];
    for (const [name, node] of map) {
      const childPath = `${dirPath}${name}`;
      if (node.children) {
        const dirPathWithSlash = `${childPath}/`;
        jarTreeCacheSet(dirPathWithSlash, walk(node.children, dirPathWithSlash));
        dirs.push({ name, path: dirPathWithSlash, is_dir: true, size: 0, extension: null });
      } else {
        const e = node.entry!;
        files.push({
          name,
          path: childPath,
          is_dir: false,
          size: e.size,
          // 无点名的 extension 是 null（不是 ''）：FileEntry 契约如此，保持原样
          extension: name.includes('.') ? getExtension(name, { lower: true }) : null,
        });
      }
    }
    dirs.sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase()));
    files.sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase()));
    return [...dirs, ...files];
  };
  return walk(root, base);
}

/* ---- Entry ---- */
interface EntryProps {
  e: FileEntry;
  /** 预计算的左侧缩进像素值 */
  indentPx: number;
  /** 定位目标路径（标签右键「在目录树中定位」触发）：目录自动展开链，文件滚动高亮 */
  revealPath: string | null;
  /** 定位触发信号：每次请求 +1（同一路径重复点击也生效） */
  revealSeq: number;
  onSelect: (path: string) => void;
  /** 子级缩进像素值（indentPx + INDENT_STEP） */
  childIndentPx: number;
  /**
   * 本行在树里的层级（根行 = 1），只用于 `aria-level`。
   *
   * 为什么必须显式传：行的 DOM 结构是「父行的兄弟节点里放子级」，层级**不由 DOM 嵌套
   * 表达**——不传的话读屏软件只能报出一串没有深浅的条目（树形结构最有用的那部分信息）。
   */
  level: number;
  /**
   * 重新列出**本节点所在的目录**（删除成功后调用）。
   *
   * 为什么由父级下发：被删掉的这一行消失与否，只有父级的 `kids` 说了算——本节点自己
   * 刷不了自己。根节点的子级由 `FileTree` 传 `loadRoot`，其余由父 `Entry` 传它的 `reloadDir`。
   */
  reloadParent: () => void;
  /** 新建/重命名入口（弹窗状态统一由 FileTree 管理；回调引用稳定，不影响 Entry 的 memo） */
  onCreateFile: (parentDir: string, reload: () => void) => void;
  onCreateDir: (parentDir: string, reload: () => void) => void;
  onRename: (path: string, currentName: string, isDir: boolean, reload: () => void) => void;
}

/** 新建/重命名弹窗的待办请求（Entry 与树根共用，弹窗只渲染一次） */
type NameDialogState =
  | { mode: 'create-file' | 'create-dir'; parentDir: string; reload: () => void }
  | { mode: 'rename'; path: string; currentName: string; isDir: boolean; reload: () => void };

const Entry = memo(function Entry({
  e, indentPx, revealPath, revealSeq, onSelect, childIndentPx, level, reloadParent,
  onCreateFile, onCreateDir, onRename,
}: EntryProps) {
  const [open, setOpen] = useState(false);
  const [kids, setKids] = useState<FileEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [hover, setHover] = useState(false);
  const [showAll, setShowAll] = useState(false);
  const [contextMenu, setContextMenu] = useState<{ x: number; y: number } | null>(null);
  /**
   * 删除确认框：null = 未打开。`total/dirty` 在**点菜单那一刻**算好存下来。
   *
   * 为什么不在渲染时算：那要订阅 `useEditorStore(s => s.tabs)`，而 Entry 是整棵树的一份
   * ——每次开关/切换标签都会让所有已展开的行重渲染（同 PERF-18 的教训）。
   */
  const [pendingDelete, setPendingDelete] = useState<{ total: number; dirty: number } | null>(null);
  const [deleting, setDeleting] = useState(false);
  /** 正在往本目录粘贴：大目录复制很慢，没有这个的话界面几十秒看起来像没反应 */
  const [pasting, setPasting] = useState(false);
  /** 展开请求序号：加载中折叠后丢弃过期响应，避免目录被意外重新展开 */
  const toggleSeqRef = useRef(0);
  /** 实时刷新序号（与 toggleSeqRef 分开：文件监听触发的刷新不能把用户正在进行的展开响应作废） */
  const liveSeqRef = useRef(0);
  const entryRef = useRef<HTMLDivElement | null>(null);
  // 只订阅"我这个节点是否被选中"这一个布尔（PERF-18）：订阅整个 selectedPath 会让
  // 每次选中都重渲染整棵已展开子树（见 stores/fileTreeStore.ts 的说明）
  const selected = useFileTreeStore(s => s.selectedPath === e.path);
  /** 定位目标文件（滚动 + 高亮） */
  const reveal = revealPath === e.path;

  /** 可展开节点：磁盘目录 / 磁盘 jar / jar 内目录（jar://…/）/ jar 内嵌套 jar */
  const isJarPath = e.path.startsWith('jar://');
  const isJarFile = getExtension(e.name, { lower: true }) === 'jar';
  const expandable = e.is_dir || isJarFile;

  /** 重新加载当前磁盘目录内容（展开与粘贴后刷新共用）。序号复用：粘贴刷新不会与过期展开响应竞争 */
  const reloadDir = useCallback(async () => {
    const seq = ++toggleSeqRef.current;
    setLoading(true);
    try {
      const list = await listDirectory(e.path);
      if (seq !== toggleSeqRef.current) return;
      setKids(list);
      setShowAll(false);
      setOpen(true);
    } catch (err) {
      if (seq !== toggleSeqRef.current) return;
      reportError('刷新目录失败', err);
    } finally {
      if (seq === toggleSeqRef.current) setLoading(false);
    }
  }, [e.path]);

  const toggle = useCallback(async () => {
    if (!expandable) return;
    if (open) { setOpen(false); return; }
    const seq = ++toggleSeqRef.current;
    setLoading(true);
    try {
      if (isJarPath) {
        // jar 内目录：展开构建时预缓存的子树
        let cached = jarTreeCache.get(e.path);
        if (!cached) {
          // 缓存未命中（被 LRU 淘汰，或首次进入）：重新列出**承载它的那一层**并重建虚拟树，
          // 重建过程会把整棵子树的目录都回填进缓存。不能落到下面的"按嵌套 jar 处理"分支——
          // 那会把普通目录当成嵌套 jar 去打开，必然失败。
          const { jarPath, nested } = parseJarVirtualPath(e.path);
          const list = await listJar(jarPath, nested);
          if (seq !== toggleSeqRef.current) return;
          buildJarTree(jarPath, nested, list);
          cached = jarTreeCache.get(e.path);
        }
        if (cached) {
          if (seq !== toggleSeqRef.current) return;
          setKids(cached);
          setOpen(true);
          return;
        }
        // jar 内嵌套 jar：列出下一层条目
        const { jarPath, nested, name } = parseJarVirtualPath(e.path);
        const chain = [...nested, name];
        const list = await listJar(jarPath, chain);
        if (seq !== toggleSeqRef.current) return;
        setKids(buildJarTree(jarPath, chain, list));
        setOpen(true);
        return;
      }
      if (isJarFile) {
        // 磁盘上的 jar：列出条目为虚拟子树
        const list = await listJar(e.path, []);
        if (seq !== toggleSeqRef.current) return;
        setKids(buildJarTree(e.path, [], list));
        setOpen(true);
        return;
      }
      reloadDir();
    } catch (err) {
      if (seq !== toggleSeqRef.current) return;
      reportError('展开目录失败', err);
    } finally {
      if (seq === toggleSeqRef.current) setLoading(false);
    }
  }, [e, open, expandable, isJarPath, isJarFile, reloadDir]);

  const go = () => {
    onSelect(e.path);
    if (expandable) { toggle(); } else { loadAndOpenFile(e.path, e.name); }
  };

  /**
   * 行上的键盘操作（UX-7）。
   *
   * 此前整棵树是鼠标专属的：行是 `div` + `onClick`，键盘**完全无法选中或打开文件**——
   * 而文件树正是打开文件的主入口（没有它，键盘用户一个文件也打不开）。
   * 键位照 ARIA tree 的通行约定：上下移动、左右收起/展开、Enter 激活。
   */
  const handleKeyDown = (ev: React.KeyboardEvent<HTMLDivElement>) => {
    switch (ev.key) {
      case 'Enter':
        // 与单击同一件事（`go`）：目录收起/展开，文件打开
        ev.preventDefault();
        go();
        break;
      case 'ArrowDown':
      case 'ArrowUp':
        if (focusRowStep(ev.currentTarget, ev.key === 'ArrowDown' ? 1 : -1)) ev.preventDefault();
        break;
      case 'ArrowRight':
        if (expandable && !open) { ev.preventDefault(); void toggle(); }
        break;
      case 'ArrowLeft': {
        if (expandable && open) { ev.preventDefault(); setOpen(false); break; }
        // 收起状态的目录行与文件行：回到父行。否则键盘一旦走进行下面的子树，
        // 就只能靠 Tab 一寸寸退出去（那里每一行都是 Tab 停靠点）
        // DOM 结构是「entry wrapper 里先放本行、再放子级 wrapper」：父行是 wrapper
        // 的兄弟节点而不是祖先（旧实现的 parentElement.closest 永远返回 null）。
        const entryWrapper = ev.currentTarget.parentElement;
        const parentRow = entryWrapper?.parentElement
          ?.querySelector<HTMLElement>(':scope > [role="treeitem"]');
        if (parentRow) { ev.preventDefault(); parentRow.focus(); }
        break;
      }
      default:
        break;
    }
  };

  // 定位请求（点击标签栏定位图标）：revealPath 在此目录下 → 自动加载并展开。
  // 触发信号用 revealSeq（同一路径重复点击也生效）；依赖不含 open——用户手动收起后不会被重新展开
  useEffect(() => {
    if (!e.is_dir || !revealPath || open) return;
    if (!revealPath.startsWith(e.path + '/')) return;
    const seq = ++toggleSeqRef.current;
    setLoading(true);
    listDirectory(e.path)
      .then(list => { if (seq === toggleSeqRef.current) { setKids(list); setOpen(true); } })
      .catch((err: unknown) => {
        if (seq !== toggleSeqRef.current) return;
        reportError('展开目录失败', err, { variant: 'warning' });
      })
      .finally(() => { if (seq === toggleSeqRef.current) setLoading(false); });
    // 依赖不含 open：open 故意不入依赖（见上方注释）
  }, [revealSeq, e.path, e.is_dir]);

  // 定位到目标文件：滚动使其尽量居中（上下留出上下文）。
  // 同步选中态：避免与之前点击选中的文件残留两个高亮
  useEffect(() => {
    if (!reveal) return;
    // 命中定位：标记已消费（EditorTabs 据此判断"目录树未展开"给出提示）
    useEditorStore.getState().markRevealConsumed();
    entryRef.current?.scrollIntoView({ block: 'center' });
    onSelect(e.path);
    // 触发信号用 revealSeq（reveal 由 revealPath 推导，不入依赖）
  }, [revealSeq]);

  /**
   * 实时刷新：只在本目录**展开状态下**订阅它的直接子项变化（收起 / 卸载由 effect cleanup
   * 退订，后端随即 unwatch）。重新列目录失败时安静返回——目录可能刚被删/改名，父目录的
   * 刷新会把这一行移除；用户会看到变化，不该弹「刷新目录失败」。
   */
  const refreshFolder = useCallback(async () => {
    if (!e.is_dir || isJarPath) return;
    const seq = ++liveSeqRef.current;
    try {
      const list = await listDirectory(e.path);
      if (seq !== liveSeqRef.current) return;
      setKids(prev => (sameDirEntries(prev, list) ? prev : list));
    } catch {
      // 见上：目录被删 / 改名时由父目录刷新收敛
    }
  }, [e.path, e.is_dir, isJarPath]);

  useEffect(() => {
    if (!open || !e.is_dir || isJarPath) return;
    return subscribeTreeDir(e.path, () => { void refreshFolder(); });
  }, [open, e.is_dir, e.path, isJarPath, refreshFolder]);

  // 在资源管理器中打开（openInExplorer 内部已带失败提示）
  const handleOpenInExplorer = () => {
    setContextMenu(null);
    void openInExplorer(e.path);
  };

  // 复制路径（剪贴板受权限门控，成功/失败提示统一在 copyText 里）
  const handleCopyPath = async () => {
    setContextMenu(null);
    await copyText(e.path, '路径');
  };

  // 复制文件名
  const handleCopyName = async () => {
    setContextMenu(null);
    await copyText(e.name, '文件名');
  };

  // 搜索文件内容（目录 → 搜该目录；文件 → 搜该文件自身）
  const handleOpenSearch = () => {
    setContextMenu(null);
    useSearchModalStore.getState().openSearch(e.path, e.name);
  };

  // 复制文件/文件夹到系统剪贴板（可在资源管理器中 Ctrl+V 粘贴）
  const handleCopy = async () => {
    setContextMenu(null);
    try {
      await copyFilesToClipboard([e.path]);
      showNotification({ variant: 'success', title: '已复制，可在资源管理器中粘贴' });
    } catch (err) {
      reportError('复制到剪贴板失败', err);
    }
  };

  // 粘贴系统剪贴板中的文件到当前目录（成功后刷新目录）
  const handlePaste = async () => {
    setContextMenu(null);
    await pasteInto(e.path, reloadDir, setPasting);
  };

  /**
   * 粘贴到「同级」——粘到本行**所在的目录**。
   *
   * 文件行没有"里面"可粘，而想在同级放一份（复制出 `x (2).txt`）时，此前只能绕道去
   * 右键它所在的那个目录；目录被折叠、或滚出视野时那个手势就没了着落。
   *
   * 刷新直接复用 `reloadParent`：目标目录正是它负责列出的那个目录
   * （根层由 FileTree 传 `loadRoot`，其余由父 Entry 传它的 `reloadDir`）。
   */
  const handlePasteSibling = async () => {
    setContextMenu(null);
    await pasteInto(parentDir(e.path), reloadParent, setPasting);
  };

  // 打开删除确认框。受影响标签数在这一刻定下来（点了菜单到确认之间界面被遮罩挡住，不会变）
  const handleDeleteClick = () => {
    setContextMenu(null);
    const { tabs, dirtyIds } = useEditorStore.getState();
    const affected = tabsUnderPath(tabs, e.path);
    setPendingDelete({
      total: affected.length,
      dirty: affected.filter(t => dirtyIds.includes(t.id)).length,
    });
  };

  const handleDelete = async () => {
    setDeleting(true);
    try {
      await deletePath(e.path);
    } catch (err) {
      // 失败留在确认框里：用户可以重试，或先去关掉占着它的程序——不必重新右键一次
      reportError(`删除「${e.name}」失败`, err);
      setDeleting(false);
      return;
    }
    // 指向它的标签一并关掉。目录被删时是整棵子树的标签——不关的话它们留在那儿，
    // 点回去只会得到"文件不存在"，而用户刚刚才亲手删掉它
    const editor = useEditorStore.getState();
    const affected = tabsUnderPath(editor.tabs, e.path);
    if (affected.length > 0) editor.closeTabs(affected.map(t => t.id));
    showNotification({ variant: 'warning', title: `已删除「${e.name}」`, description: '已移入系统回收站（无法回收的大文件会被永久删除）' });
    setPendingDelete(null);
    setDeleting(false);
    // 刷新父目录：本行随之从列表里消失，本组件也就卸载了
    reloadParent();
  };

  // 右键菜单
  const handleContextMenu = (ev: React.MouseEvent) => {
    ev.preventDefault();
    ev.stopPropagation();
    setContextMenu({ x: ev.clientX, y: ev.clientY });
  };

  const iconSvg = e.is_dir
    ? (open ? FolderOpen : FolderClosed)
    : getIconSvg(getExtension(e.name, { lower: true }));
  /** 生成物/依赖目录名淡化（规则表见 fileColors.ts） */
  const dirColor = e.is_dir ? getDirColorClass(e.name) : null;

  return (
    <div>
      <div
        ref={entryRef}
        // 行本身可聚焦（UX-7）：Tab 能进树，进入后用方向键走位。
        // `focus-visible` 而不是 `focus`：鼠标点击不该留下焦点环（同 ContextMenu 的口径）
        className={`relative z-10 flex items-center h-[28px] cursor-pointer gap-1 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-nexus-accent ${
          selected || reveal
            ? 'bg-nexus-selected text-nexus-text'
            : 'text-nexus-text-muted hover:bg-nexus-hover'
        }`}
        style={{ paddingLeft: `${indentPx}px`, paddingRight: 10 }}
        role="treeitem"
        aria-level={level}
        // 叶子节点不写 aria-expanded：它表达的是"可展开且**当前**展开/收起"，
        // 给文件行写上等于告诉读屏软件"这个文件可以展开"
        aria-expanded={expandable ? open : undefined}
        aria-selected={selected || reveal}
        tabIndex={0}
        onClick={go}
        onKeyDown={handleKeyDown}
        onContextMenu={handleContextMenu}
        onMouseEnter={() => setHover(true)}
        onMouseLeave={() => setHover(false)}
      >
        {expandable && (open || hover) && <Chevron open={open} />}
        {(!expandable || (!open && !hover)) && <span className="w-[10px] flex-shrink-0" />}

        <SvgIcon
          svg={iconSvg}
          className={`flex-shrink-0 flex items-center justify-center ${e.is_dir ? 'text-nexus-muted' : 'text-nexus-text-muted'}`}
          style={{ width: 16, height: 16 }}
        />

        <span className={`truncate text-[13px] ml-1 ${dirColor ?? ''}`}>
          {e.name}
        </span>
      </div>

      {/* 粘贴进行中：粘贴几百 MB 的目录要跑几十秒，此前这段时间界面上一点动静都没有，
          看起来像"点了没反应"。行内显示（与展开时的 "…" 同一套视觉），不挡操作 */}
      {pasting && (
        <div
          className="text-[11px] text-nexus-muted py-0.5 relative z-10"
          // 目录行：对齐它的子级（东西会出现在那儿）；文件行：粘的是「同级」，
          // 东西落在本行旁边，所以对齐本行
          style={{ paddingLeft: `${(e.is_dir ? childIndentPx : indentPx) + 20}px` }}
        >
          正在粘贴…
        </div>
      )}

      {/* 右键菜单 */}
      {contextMenu && (
        <ContextMenu x={contextMenu.x} y={contextMenu.y} onClose={() => setContextMenu(null)}>
          {/* 磁盘 jar：打开浏览器标签视图 */}
          {isJarFile && !isJarPath && (
            <div className="py-1.5 px-1.5">
              <ContextMenuItem
                iconBox
                icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                  <rect x="1" y="2" width="8" height="6" rx="1"/>
                  <path d="M3.5 2v1M6.5 2v1"/>
                </svg>}
                label="打开 jar 浏览器"
                onClick={() => {
                  setContextMenu(null);
                  loadAndOpenFile(e.path, e.name);
                }}
              />
            </div>
          )}

          {/* 搜索文件内容（主操作，独立一组；jar 虚拟节点不支持） */}
          {!isJarPath && (
            <div className={`py-1.5 px-1.5 ${isJarFile ? 'border-t border-nexus-border/30' : ''}`}>
              <ContextMenuItem
                iconBox
                icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                  <circle cx="4.2" cy="4.2" r="3"/><line x1="6.5" y1="6.5" x2="8.8" y2="8.8"/>
                </svg>}
                label="搜索文件内容"
                onClick={handleOpenSearch}
              />
            </div>
          )}

          {/* 新建：只有目录行有落点（文件行没有"里面"） */}
          {!isJarPath && e.is_dir && (
            <div className="border-t border-nexus-border/30 py-1.5 px-1.5">
              <ContextMenuItem
                iconBox
                icon={NEW_FILE_ICON}
                label="新建文件"
                onClick={() => {
                  setContextMenu(null);
                  onCreateFile(e.path, reloadDir);
                }}
              />
              <ContextMenuItem
                iconBox
                icon={NEW_FOLDER_ICON}
                label="新建文件夹"
                onClick={() => {
                  setContextMenu(null);
                  onCreateDir(e.path, reloadDir);
                }}
              />
            </div>
          )}

          {/* 复制 / 粘贴（磁盘节点；jar 虚拟节点不支持） */}
          {!isJarPath && (
            <div className="border-t border-nexus-border/30 py-1.5 px-1.5">
              <ContextMenuItem
                iconBox
                icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                  <rect x="3.5" y="0.8" width="5.5" height="6" rx="0.8"/>
                  <rect x="1" y="3.2" width="5.5" height="6" rx="0.8"/>
                </svg>}
                label="复制"
                onClick={handleCopy}
              />

              {/* 「粘贴」的落点随行类型变：目录行 = 粘进它里面，文件行 = 粘到它旁边
                  （同一套心智模型：粘到这一行所在的目录） */}
              {e.is_dir ? (
                <ContextMenuItem
                  iconBox
                  icon={PASTE_ICON}
                  label="粘贴到此处"
                  onClick={handlePaste}
                />
              ) : (
                <ContextMenuItem
                  iconBox
                  icon={PASTE_ICON}
                  label="粘贴到同级"
                  onClick={handlePasteSibling}
                />
              )}
            </div>
          )}

          {/* 在资源管理器中打开 / 复制路径 / 复制文件名 */}
          <div className="border-t border-nexus-border/30 py-1.5 px-1.5">
            {!isJarPath && (
              <ContextMenuItem
                iconBox
                icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                  <path d="M1.5 3h2l1-1.5h4a1 1 0 011 1v5.5a1 1 0 01-1 1h-7a1 1 0 01-1-1V3z"/>
                </svg>}
                label="在资源管理器中打开"
                onClick={handleOpenInExplorer}
              />
            )}

            <ContextMenuItem
              iconBox
              icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                <rect x="3" y="3" width="5" height="5.5" rx=".8"/>
                <path d="M2 2.5v4.5h.5V3.5h4V2.5H3a.5.5 0 00-.5.5z"/>
              </svg>}
              label="复制路径"
              onClick={handleCopyPath}
            />

            <ContextMenuItem
              iconBox
              icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                <rect x="1" y="2" width="8" height="6" rx="1"/>
                <path d="M3 4h4M3 6h2"/>
              </svg>}
              label="复制文件名"
              onClick={handleCopyName}
            />
          </div>

          {/* 重命名：磁盘节点；jar 虚拟节点不参与 */}
          {!isJarPath && (
            <div className="border-t border-nexus-border/30 py-1.5 px-1.5">
              <ContextMenuItem
                iconBox
                icon={RENAME_ICON}
                label="重命名"
                onClick={() => {
                  setContextMenu(null);
                  onRename(e.path, e.name, e.is_dir, reloadParent);
                }}
              />
            </div>
          )}

          {/* 删除：单独一组放最后（破坏性动作不与复制类混排，与项目/服务菜单的排法一致）。
              jar 虚拟节点不参与——它们在磁盘上没有对应对象 */}
          {!isJarPath && (
            <div className="border-t border-nexus-border/30 py-1.5 px-1.5">
              <ContextMenuItem iconBox tone="danger" icon={TRASH_ICON} label="删除" onClick={handleDeleteClick} />
            </div>
          )}
        </ContextMenu>
      )}

      {/* 删除确认：写清"进的是回收站"与"会连带关掉哪些标签"，因为这两件用户看不见 */}
      <Modal open={!!pendingDelete} title="确认删除" onClose={() => setPendingDelete(null)}>
        <div className="space-y-4">
          <p className="text-[13px] text-nexus-text">
            确定要删除{e.is_dir ? '文件夹' : '文件'}{' '}
            <span className="text-nexus-warning font-medium">「{e.name}」</span> 吗？
          </p>
          {/* 不承诺"一定能找回"（CQ-42）：后端走的是 `FOF_ALLOWUNDO`，语义是"**能**回收才回收"，
              超过回收站配额的单个大文件、网络驱动器上的文件会被直接永久删除，而
              `FOF_NO_UI` 连 shell 本要弹的那句警告也一并压掉了——用户看不到第二次机会 */}
          <p className="text-[12px] text-nexus-muted">
            {e.is_dir
              ? '该文件夹及其下的全部内容都会被移入系统回收站；无法回收时（如超过回收站配额的大文件）会被永久删除。'
              : '将移入系统回收站；无法回收时（如超过回收站配额的大文件）会被永久删除。'}
          </p>
          {pendingDelete !== null && pendingDelete.total > 0 && (
            <p className={`text-[12px] ${pendingDelete.dirty > 0 ? 'text-nexus-warning' : 'text-nexus-muted'}`}>
              {pendingDelete.dirty > 0
                ? `编辑器中已打开的 ${pendingDelete.total} 个标签会一并关闭，其中 ${pendingDelete.dirty} 个有未保存的更改，这些更改将丢失。`
                : `编辑器中已打开的 ${pendingDelete.total} 个标签会一并关闭。`}
            </p>
          )}
          <div className="flex items-center justify-end gap-2">
            <button
              className="px-4 py-1.5 text-[12px] text-nexus-text-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
              onClick={() => setPendingDelete(null)}
            >取消</button>
            <button
              className="px-5 py-1.5 text-[13px] bg-nexus-error text-white rounded hover:bg-nexus-error/80 disabled:opacity-40"
              disabled={deleting}
              onClick={handleDelete}
            >{deleting ? '删除中…' : '确认删除'}</button>
          </div>
        </div>
      </Modal>

      {open && expandable && (
        <>
          {loading && (
            <div className="text-[11px] text-nexus-muted py-0.5 relative z-10" style={{ paddingLeft: `${childIndentPx + 20}px` }}>…</div>
          )}
          {!loading && (showAll ? kids : kids.slice(0, INITIAL_RENDER_LIMIT)).map(k => (
            <Entry key={k.path} e={k} indentPx={childIndentPx} revealPath={revealPath} revealSeq={revealSeq} onSelect={onSelect} childIndentPx={childIndentPx + INDENT_STEP} level={level + 1} reloadParent={reloadDir} onCreateFile={onCreateFile} onCreateDir={onCreateDir} onRename={onRename} />
          ))}
          {!loading && !showAll && kids.length > INITIAL_RENDER_LIMIT && (
            <div
              className="text-[11px] text-nexus-muted py-0.5 cursor-pointer hover:text-nexus-text relative z-10"
              style={{ paddingLeft: `${childIndentPx + 20}px` }}
              onClick={(ev) => { ev.stopPropagation(); setShowAll(true); }}
            >
              还有 {kids.length - INITIAL_RENDER_LIMIT} 项…
            </div>
          )}
        </>
      )}
    </div>
  );
});

/* ---- root ---- */
export function FileTree({ rootPath, embedded, kind = 'service', refreshSeq }: {
  rootPath?: string;
  embedded?: boolean;
  /**
   * 这棵树代表谁：服务的工作目录（默认）还是项目自己的目录。
   * 只影响定位时的平局优先级——服务根与项目根**相同时**（项目根正好是某服务的工作目录），
   * 该由服务树响应（它才是"主角"）。
   */
  kind?: 'project' | 'service';
  /**
   * 父级（标题行右键）新建文件/文件夹后递增，触发根目录重新加载。
   * 树根没有可供 `reloadParent` 刷新的父行，只能由外部给一个刷新信号。
   */
  refreshSeq?: number;
}) {
  // 首帧就取缓存：重新展开时挂载即渲染上次的列表，不再先闪一帧空态（见 rootEntriesCache）
  const [entries, setEntries] = useState<FileEntry[]>(
    () => (rootPath ? rootEntriesCache.get(rootPath) ?? [] : []),
  );
  /**
   * 根目录是否已有过一次列表结果（缓存命中也算）。
   *
   * 「空目录」是个**结论**，只能在"确实列过且确实为空"时说；加载中它是个错误结论，
   * 而且那 80px 的空态高度会先撑开、再被真正的树顶掉——正是展开闪烁的另一半。
   */
  const [loaded, setLoaded] = useState(() => !!rootPath && rootEntriesCache.has(rootPath));
  /** 根节点同样先渲染前 200 项：后端允许单目录 2 万条，一次性挂载会让树卡死 */
  const [showAllRoot, setShowAllRoot] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  /** 选中态放 store（PERF-18）：见 stores/fileTreeStore.ts——作为 prop 下发会重渲染整棵子树 */
  const setSelectedPath = useFileTreeStore(s => s.setSelectedPath);
  /** 活动标签路径：打开/切换文件时同步为树选中态（保持单一高亮） */
  const activeTabPath = useEditorStore(s => s.tabs.find(t => t.id === s.activeTabId)?.path ?? null);
  /** 定位请求（标签右键「在目录树中定位」触发）：路径 + 信号 */
  const revealPath = useEditorStore(s => s.revealPath);
  const revealSeq = useEditorStore(s => s.revealSeq);

  /** 本树在定位竞争里的身份。**引用必须稳定**：每次渲染都新建对象会让下面的 effect 反复重登记 */
  const target = useMemo<RevealTarget>(
    () => ({ root: rootPath ?? '', priority: REVEAL_PRIORITY[kind] }),
    [rootPath, kind],
  );
  useEffect(() => {
    mountedTrees.push(target);
    return () => {
      const i = mountedTrees.indexOf(target);
      if (i >= 0) mountedTrees.splice(i, 1);
    };
  }, [target]);

  /**
   * 只让"最具体的那棵树"响应定位：不是它就把 `revealPath` 传成 null。
   *
   * `Entry` 的两条定位 effect 前提分别是 `!revealPath`（展开链）与 `!reveal`（命中高亮），
   * 传 null 即自然全不动作——**Entry 一行都不用改**。规则本身见 `utils/fileTree.ts`。
   */
  const revealForMe = pickRevealTarget(mountedTrees, revealPath ?? '') === target ? revealPath : null;

  // 打开/切换文件 → 树选中态跟随 + 清除定位标记（定位高亮是临时的，
  // 用户切换文件后以当前选中文件为主，避免两个高亮）。
  // 无条件赋值（含 null）：关掉最后一个标签后 activeTabPath 变 null，本地选中必须一起清，
  // 否则树里仍高亮着已关闭的文件（选中态与编辑器各说一套真相）
  useEffect(() => {
    setSelectedPath(activeTabPath);
    if (activeTabPath) useEditorStore.getState().clearReveal();
  }, [activeTabPath, setSelectedPath]);

  // 用户手动点击树节点：同样以新选中为主，清除定位标记。
  // useCallback 稳定引用：Entry 是 memo 的，回调每次新身份会让整棵已展开子树白重渲染
  const handleSelect = useCallback((path: string) => {
    setSelectedPath(path);
    useEditorStore.getState().clearReveal();
    // setSelectedPath 是 zustand 的 store setter：引用恒定，进依赖不会让身份变化
  }, [setSelectedPath]);
  /** 根目录加载序号：快速切换目录时丢弃旧响应，避免显示错目录内容 */
  const rootSeqRef = useRef(0);

  const loadRoot = useCallback(async () => {
    if (!rootPath) return;
    const seq = ++rootSeqRef.current;
    try {
      const list = await listDirectory(rootPath);
      if (seq === rootSeqRef.current) {
        setEntries(prev => (sameDirEntries(prev, list) ? prev : list));
        cacheRootEntries(rootPath, list);
        setLoaded(true);
        setErr(null);
      }
    } catch (e: unknown) {
      if (seq === rootSeqRef.current) setErr(String(e));
    }
  }, [rootPath]);

  // ── 新建 / 重命名 ────────────────────────────────────────
  // 弹窗状态放在树根、只渲染一份：Entry 的行数很多，每行各挂一个 Modal 既浪费也让状态分散。
  // 三个入口回调的引用必须稳定（Entry 是 memo 的）。
  const [nameDialog, setNameDialog] = useState<NameDialogState | null>(null);

  const onCreateFile = useCallback((parentDir: string, reload: () => void) => {
    setNameDialog({ mode: 'create-file', parentDir, reload });
  }, []);

  const onCreateDir = useCallback((parentDir: string, reload: () => void) => {
    setNameDialog({ mode: 'create-dir', parentDir, reload });
  }, []);

  const onRename = useCallback((path: string, currentName: string, isDir: boolean, reload: () => void) => {
    setNameDialog({ mode: 'rename', path, currentName, isDir, reload });
  }, []);

  const handleNameSubmit = useCallback(async (name: string) => {
    const req = nameDialog;
    if (!req) return;
    if (req.mode === 'rename') {
      const newPath = await renamePath(req.path, name);
      // 标签/缓存/定位请求跟着换路径；否则已打开的文件点回去就是"不存在"
      useEditorStore.getState().remapPaths(req.path, newPath, req.isDir);
      const selected = useFileTreeStore.getState().selectedPath;
      const remappedSelected = selected
        ? remapPath(selected, req.path, newPath, req.isDir)
        : null;
      if (remappedSelected) setSelectedPath(remappedSelected);
      setNameDialog(null);
      req.reload();
      showNotification({ variant: 'success', title: `已重命名为「${name}」` });
      return;
    }

    const created = req.mode === 'create-file'
      ? await createFile(req.parentDir, name)
      : await createDir(req.parentDir, name);
    setNameDialog(null);
    req.reload();
    if (req.mode === 'create-file') {
      // 空文件直接打开；打开失败只提示，文件本身已经建成
      void loadAndOpenFile(created, name).catch(err => reportError('打开新建文件失败', err));
    } else {
      setSelectedPath(created);
    }
  }, [nameDialog, setSelectedPath]);

  useEffect(() => {
    setShowAllRoot(false);
    if (!rootPath) { setEntries([]); setErr(null); setLoaded(false); return; }
    // 换了根路径（同一个组件实例被复用）时先摆上缓存/空列表，再由 loadRoot 刷新；
    // 挂载场景的初值已在 useState 里取过，这里对同一份缓存再赋一次不会造成可见变化
    const cached = rootEntriesCache.get(rootPath);
    setEntries(cached ?? []);
    setLoaded(!!cached);
    setErr(null);
    loadRoot();
  }, [loadRoot, rootPath]);

  // 标题行新建后刷新根目录：只认"序号变化"，挂载时的初值与 ref 相同，不会重复加载
  const refreshSeqRef = useRef(refreshSeq ?? 0);
  useEffect(() => {
    if (refreshSeq === undefined) return;
    if (refreshSeq === refreshSeqRef.current) return;
    refreshSeqRef.current = refreshSeq;
    void loadRoot();
  }, [refreshSeq, loadRoot]);

  // 实时刷新：树根挂载期间订阅它的直接子项变化；卸载（收起 / 切换项目）即退订
  useEffect(() => {
    if (!rootPath) return;
    return subscribeTreeDir(rootPath, () => { void loadRoot(); });
  }, [rootPath, loadRoot]);

  /** 空白区域右键菜单（仅根目录存在时）：粘贴系统剪贴板文件到项目根 */
  const [rootMenu, setRootMenu] = useState<{ x: number; y: number } | null>(null);
  /** 正在往树根粘贴（树根没有对应的行，进行中提示只能挂在列表上） */
  const [pastingRoot, setPastingRoot] = useState(false);

  const handlePasteToRoot = async () => {
    setRootMenu(null);
    if (!rootPath) return;
    await pasteInto(rootPath, loadRoot, setPastingRoot);
  };

  const basePadding = embedded ? 4 : BASE_PADDING;

  return (
    <div className={`${embedded ? '' : 'h-full bg-nexus-surface'} flex flex-col select-none`}>
      {!embedded && (
        <div className="flex items-center h-[30px] px-4 text-[11px] font-semibold text-nexus-muted uppercase tracking-wider flex-shrink-0">
          {rootPath ? rootPath.split(/[/\\]/).pop() ?? '资源管理器' : '资源管理器'}
        </div>
      )}

      <div
        // 行的键盘走位靠 `closest('[role="tree"]')` 限定作用域（页面上同时存在项目树与
        // 多棵服务树），所以这个角色不是装饰，是 `focusRowStep` 的锚点
        role="tree"
        aria-label={rootPath ? `文件树：${rootPath.split(/[/\\]/).filter(Boolean).pop() ?? ''}` : '文件树'}
        className={`overflow-y-auto overflow-x-hidden py-0.5 ${embedded ? '' : 'flex-1'}`}
        onContextMenu={(ev) => {
          // 空白区域右键 → 粘贴到项目根（节点自身的 contextmenu 已 stopPropagation，不会冲突）
          if (!rootPath) return;
          ev.preventDefault();
          setRootMenu({ x: ev.clientX, y: ev.clientY });
        }}
      >
        {!rootPath && (
          <div className="px-4 py-10 text-center text-[11px] text-nexus-muted">
            <p className="mb-1">没有打开的文件夹</p>
            <p className="text-[10px] opacity-60">文件 → 打开文件夹</p>
          </div>
        )}
        {rootPath && pastingRoot && (
          <div className="px-4 py-1 text-[11px] text-nexus-muted">正在粘贴到根目录…</div>
        )}
        {rootPath && err && (
          <div className="px-4 py-10 text-center text-[11px] text-nexus-error">{err}</div>
        )}
        {/* 「空目录」只在**列过一次且确实为空**时说：加载中/首次挂载时它不是结论
            （否则展开时会先闪 80px 高的空态，再被真正的树顶掉——见 loaded 的说明） */}
        {rootPath && !err && loaded && entries.length === 0 && (
          <div className="px-4 py-10 text-center text-[11px] text-nexus-muted">空目录</div>
        )}
        {!err && (showAllRoot ? entries : entries.slice(0, INITIAL_RENDER_LIMIT)).map(ent => (
          <Entry key={ent.path} e={ent} indentPx={basePadding} revealPath={revealForMe} revealSeq={revealSeq} onSelect={handleSelect} childIndentPx={basePadding + INDENT_STEP} level={1} reloadParent={loadRoot} onCreateFile={onCreateFile} onCreateDir={onCreateDir} onRename={onRename} />
        ))}
        {!err && !showAllRoot && entries.length > INITIAL_RENDER_LIMIT && (
          <div
            className="text-[11px] text-nexus-muted py-0.5 cursor-pointer hover:text-nexus-text relative z-10"
            style={{ paddingLeft: `${basePadding + 20}px` }}
            onClick={(ev) => { ev.stopPropagation(); setShowAllRoot(true); }}
          >
            还有 {entries.length - INITIAL_RENDER_LIMIT} 项…
          </div>
        )}

        {/* 空白区域右键菜单：搜索整个树根 / 粘贴到项目根目录 */}
        {rootMenu && rootPath && (
          <ContextMenu
            x={rootMenu.x}
            y={rootMenu.y}
            onClose={() => setRootMenu(null)}
            className="py-1.5 px-1.5"
          >
            {/* 搜索整个树根：节点右键只能搜"那一个目录/文件"，这里补上"从根搜"——
                项目树的根节点没有对应的行（embedded 不渲染根），空白区是另一个自然入口 */}
            <div className="pb-1.5 mb-1 border-b border-nexus-border/30">
              <ContextMenuItem
                iconBox
                icon={NEW_FILE_ICON}
                label="新建文件"
                onClick={() => {
                  setRootMenu(null);
                  onCreateFile(rootPath, loadRoot);
                }}
              />
              <ContextMenuItem
                iconBox
                icon={NEW_FOLDER_ICON}
                label="新建文件夹"
                onClick={() => {
                  setRootMenu(null);
                  onCreateDir(rootPath, loadRoot);
                }}
              />
            </div>
            <ContextMenuItem
              iconBox
              icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                <circle cx="4.2" cy="4.2" r="3"/><line x1="6.5" y1="6.5" x2="8.8" y2="8.8"/>
              </svg>}
              label="搜索文件内容"
              onClick={() => {
                setRootMenu(null);
                // 标题取根目录名（filter(Boolean) 顺带处理结尾斜杠）
                useSearchModalStore.getState().openSearch(
                  rootPath,
                  rootPath.split(/[/\\]/).filter(Boolean).pop() ?? '根目录',
                );
              }}
            />
            <ContextMenuItem
              iconBox
              icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2">
                <rect x="2" y="1.2" width="6" height="7.6" rx="0.8"/>
                <path d="M4.5 2.7h1"/>
                <path d="M5 4.5v3M3.7 6.2 5 7.5l1.3-1.3"/>
              </svg>}
              label="粘贴到项目根目录"
              onClick={handlePasteToRoot}
            />
          </ContextMenu>
        )}
      </div>

      <NameEntryModal
        open={!!nameDialog}
        title={nameDialog?.mode === 'rename'
          ? '重命名'
          : nameDialog?.mode === 'create-dir' ? '新建文件夹' : '新建文件'}
        submitLabel={nameDialog?.mode === 'rename' ? '重命名' : '创建'}
        initialValue={nameDialog?.mode === 'rename'
          ? nameDialog.currentName
          : nameDialog?.mode === 'create-dir' ? '新建文件夹' : '新建文件'}
        selectStem={!!nameDialog && nameDialog.mode === 'rename' && !nameDialog.isDir}
        onClose={() => setNameDialog(null)}
        onSubmit={handleNameSubmit}
      />
    </div>
  );
}
