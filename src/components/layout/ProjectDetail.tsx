import { useState, useCallback, useEffect, useLayoutEffect, useMemo, useRef, lazy, Suspense } from 'react';
import { createPortal } from 'react-dom';
import { listen } from '@tauri-apps/api/event';
import { EditorTabs } from '../editor/EditorTabs';
// CodeViewer 是首屏最大的一块（CodeMirror 核心 326KB），改为按需加载（PERF-19）：
// 未打开文件时不该为它付出解析成本（冷启动首屏实测因此少 326KB raw）。
// 它与下方那些轻量查看器（图片 / hex / jar / .doc 兜底页）不同：那些各自很小，静态引入无妨。
const CodeViewer = lazy(() => import('../editor/CodeViewer').then(m => ({ default: m.CodeViewer })));
const MarkdownPreview = lazy(() => import('../editor/MarkdownPreview').then(m => ({ default: m.MarkdownPreview })));
// PDF / DOCX 查看器各自含一整套解析库（pdf.js / docx-preview + JSZip），绝不能进首屏：
// 只有真的打开这两类文件时才去加载对应 chunk。
const PdfViewer = lazy(() => import('../editor/PdfViewer').then(m => ({ default: m.PdfViewer })));
const DocxViewer = lazy(() => import('../editor/DocxViewer').then(m => ({ default: m.DocxViewer })));
import { ImageViewer } from '../editor/ImageViewer';
import { HexViewer } from '../editor/HexViewer';
import { JarViewer } from '../editor/JarViewer';
import { DocFallback } from '../editor/DocFallback';
import { LogViewer } from '../terminal/LogViewer';
import { Modal } from '../ui/Modal';
import { ContextMenu, ContextMenuItem } from '../ui/ContextMenu';
import { ErrorBoundary } from '../ui/ErrorBoundary';
import { PanelToggleIcon } from '../ui/PanelToggleIcon';
import { ResizablePanel } from './ResizablePanel';
import { ServiceTreeEntry } from './ServiceTreeEntry';
import { ServiceContextMenu } from './ServiceContextMenu';
import { TemplateTreeEntry } from './TemplateTreeEntry';
import { SearchResultPanel } from './SearchResultPanel';
import { ServiceEditPanel } from './ServiceEditPanel';
import {
  DndContext,
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
  type DragEndEvent,
} from '@dnd-kit/core';
import { SortableContext, arrayMove, sortableKeyboardCoordinates, verticalListSortingStrategy } from '@dnd-kit/sortable';
import { useProjectDetail } from '../../hooks/useProjectDetail';
import { useEditorStore, selectMdPreviewOnActiveTab } from '../../stores/editor';
import { useAiStore, selectAiRunningHere, selectAiPanelVisible } from '../../stores/aiStore';
import { selectDshUpdateVersion, useDshUpdateStore } from '../../stores/dshUpdateStore';
import { formatDshVersion } from '../../utils/dshUpdate';
import { RobotIcon } from '../ai/RobotIcon';
import { openToolsApi, parseToolCommands, serviceApi, type FailedService, type RunningService, type Service, type ServiceTemplate } from '../../services/service';
import type { NexusDataChanged, ServiceDraftPayload } from '../../services/aiService';
import { failureLabel, portConflictSummary } from '../../utils/serviceFailure';
import { openInExplorer, openTerminal, pickOpenFile, pickSaveFile } from '../../services/system';
import { useToolStore } from '../../stores/toolStore';
import { useLogStore } from '../../stores/logStore';
import { ProjectKnowledgeModal } from './ProjectKnowledgeModal';
import { useServiceActions } from '../../hooks/useServiceActions';
import { LAYOUT_KEYS, saveLayout, useLayoutStore } from '../../stores/layoutStore';
import { useRunToolCommand } from '../../hooks/useToolCommandRunner';
import { showNotification } from '../ui/Toast';
import { reportError } from '../../utils/error';
import { pruneServiceDrafts } from '../../stores/serviceDraftStore';

/**
 * 空白模板：模板库点「新建」时用它打开既有的编辑面板。
 *
 * `id` 为空是**约定**而非"缺数据"：ServiceEditPanel 的 handleSave 据此分流——
 * 有 id 走 updateTemplate，没有则走 createServiceTemplate（id 由后端生成）。
 */
const EMPTY_TEMPLATE: ServiceTemplate = {
  id: '', name: '', command: '', cwd: '',
  // 留空而不是 '[]' / '{}'：那两串是**建表时的列默认值**，不是给用户看的初始值
  // （`[]` 摆进「监听路径」框、`{}` 摆进「环境变量」框都只会让人以为要填 JSON）
  watch_paths: '', watch_include: '*', watch_exclude: '', env_vars: '',
  restart_mode: 0, enabled: true, show_file_tree: false,
  tool_commands: '[]', open_tool_id: '', created_at: '',
};

/**
 * 上半区（项目服务）的默认高度：3/5 窗口高度（扣掉 TitleBar/StatusBar 约 56px）。
 *
 * 抽成函数是为了「恢复默认布局」能复用同一份算法——重置路径若另写一遍这个公式，
 * 两处早晚不一致，而且只在特定窗口尺寸下才看得出来（"恢复默认布局恢复出另一个高度"）。
 */
function defaultTopPanelHeight(): number {
  return Math.round(Math.max(96, Math.min((window.innerHeight - 56) * 0.6, window.innerHeight - 200)));
}

interface Props {
  projectId: string;
  servicePanelCollapsed: boolean;
  onToggleServicePanel: () => void;
}

export function ProjectDetail({ projectId, servicePanelCollapsed, onToggleServicePanel }: Props) {
  const {
    detail, loadError, services, servicesLoading, loading, editingService, setEditingService,
    deleteSvcTarget, setDeleteSvcTarget, deleting,
    viewingLog, setViewingLog,
    activeTab, load, reorderServicesLocal,
    isServiceRunning, failedInfoOf, followedLogOf, runningInfoOf, handleStartAll, handleStopAll,
    handleDeleteService, handleViewLog,
  } = useProjectDetail(projectId);
  // 只订阅这个布尔：`fileContent` 由 MarkdownPreview 自己订阅（见该组件说明）。
  // 判据走 store 的选择器（按标签各记 + 默认预览），**不要在这里另算一遍**——见它的说明
  const mdPreviewOnThisTab = useEditorStore(selectMdPreviewOnActiveTab);
  /** 项目知识库管理面板（查看/纠正 AI 积累的项目事实） */
  const [knowledgeOpen, setKnowledgeOpen] = useState(false);

  /**
   * 主区当前分支的标识（日志 / 文件标签 / 空态）：分支宿主的 `key` 由它派生。
   *
   * key 随分支变化 → 切换时整块宿主重建。历史上出现过"日志已经关了、DOM 却还留在
   * 主区里"的脱节态（日志冻结不再更新、✕ 点了没反应、再打开的日志被挤到最下方）。
   * 把分支放进带 key 的宿主后，旧宿主是一个**单个宿主节点**——即便上一次的卸载没能
   * 清干净它内部的节点，整个宿主被替换时也会连同残留一并从 DOM 摘掉。
   *
   * **必须带前缀**：这个宿主的兄弟节点里有服务编辑面板，它的 key 是服务 id；而日志
   * 分支的 key 就是 `viewingLog`（也是服务 id）。同一个服务的日志开着、编辑面板也开着时，
   * 父级里会同时出现两个 `s1` —— React 报 duplicate key 后不再保证回收旧节点，
   * 表现正是"日志关不掉、新旧日志一叠一叠往下排"。
   */
  const branchKey = `branch-${viewingLog ?? activeTab?.path ?? 'empty'}`;
  const mainContentRef = useRef<HTMLDivElement>(null);
  const branchHostRef = useRef<HTMLDivElement>(null);

  /**
   * 切分支时把主区滚动位置归零（layout effect：绘制前完成）。
   *
   * 主容器是 `overflow-hidden`，但**程序化滚动仍然生效**——`EditorTabs` 会对自己
   * 的活动标签调用 `scrollIntoView`，一旦容器被滚下去，日志头部（含关闭 ✕）就被顶出
   * 可视区，表现为"日志关不掉、布局全乱"。滚动位置不属于任何一个分支的状态，
   * 切分支必须显式清零。
   */
  useLayoutEffect(() => {
    if (mainContentRef.current) mainContentRef.current.scrollTop = 0;
    if (branchHostRef.current) branchHostRef.current.scrollTop = 0;
  }, [branchKey]);

  // 工具命令执行（订阅事件流 / 跑命令 / 失败态）抽到独立 hook（ARCH-7 ②）。
  // 弹窗本身挂在 MainLayout（全局）：关掉弹窗/切项目后命令仍在后台跑，弹窗必须活得比本组件久
  const handleRunToolCommand = useRunToolCommand();

  // ── 服务模板库（全局、跨项目，右侧面板下半区） ──
  const [templates, setTemplates] = useState<ServiceTemplate[]>([]);
  const [addingTemplate, setAddingTemplate] = useState(false);
  const [editingTemplate, setEditingTemplate] = useState<ServiceTemplate | null>(null);
  const [deleteTplTarget, setDeleteTplTarget] = useState<{ id: string; name: string } | null>(null);
  const [deletingTpl, setDeletingTpl] = useState(false);
  // 上半区（项目服务）初始高度：默认 3/5 窗口高度（扣 TitleBar/StatusBar 约 56px），DB 恢复值到达后覆盖
  const [topPanelHeight, setTopPanelHeight] = useState(() => defaultTopPanelHeight());
  const topPanelMaxHeight = Math.round(window.innerHeight - 200);

  const loadTemplates = useCallback(() => {
    serviceApi.getServiceTemplates()
      .then(list => {
        setTemplates(list);
        // 模板被删除后其编辑草稿没有意义（还会让关窗确认多算一项）；服务草稿在
        // useProjectDetail 的 load 里按当前项目的服务列表清理
        pruneServiceDrafts('template', list.map(t => t.id));
      })
      .catch(e => reportError('加载模板失败', e));
  }, []);

  useEffect(() => {
    loadTemplates();
    // 布局读走 layoutStore（与 MainLayout/AiPanel 共享同一次查库）
    useLayoutStore.getState().ensureLoaded().then(l => {
      const h = l[LAYOUT_KEYS.rightPanelTopHeight];
      if (h) setTopPanelHeight(Number(h));
    }).catch(() => { /* 读失败用默认高度（ensureLoaded 内部已留痕） */ });
  }, [loadTemplates]);

  /**
   * AI 改数据后的界面刷新。
   *
   * AI 走的是后端命令，不经过前端的 load/缓存写入；不监听的话，新增的服务卡片
   * 要等用户切项目（组件重挂载）才出现。这里按域只刷新相关视图，并做 150ms 防抖
   * （AI 批量操作时不会每个命令都触发一次全量查询）。
   *
   * 不碰 `editingService`：正在编辑面板里的本地表单不会被覆盖；服务被删除时由
   * `useProjectDetail.load` 负责收起面板。
   */
  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | null = null;
    let timer: number | null = null;
    const schedule = (fn: () => void) => {
      if (timer !== null) window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        timer = null;
        if (alive) fn();
      }, 150);
    };
    void listen<NexusDataChanged>('nexus-data-changed', (ev) => {
      const d = ev.payload;
      const relevantProject = d.project_id === null || d.project_id === projectId;
      // 用户正开着某个服务的编辑面板，而 AI 改的正是它：列表照常刷新，但**不要**
      // 悄悄替换面板（面板里是本地表单状态）。提示用户关闭重开，避免他拿旧值保存后
      // 把 AI 的修改覆盖掉。删除的情况由 load() 负责收起面板。
      if (
        d.kind === 'services'
        && editingService
        && editingService.id !== ''
        && (d.changed_ids ?? []).includes(editingService.id)
      ) {
        showNotification({
          variant: 'warning',
          title: `AI 修改了正在编辑的服务「${editingService.name}」`,
          description: '面板里是修改前的内容；建议关闭面板后重新打开，避免用旧值覆盖',
          duration: 8000,
        });
      }
      if ((d.kind === 'services' || d.kind === 'tools' || d.kind === 'boot') && relevantProject) {
        schedule(() => { void load(); });
      } else if (d.kind === 'templates') {
        schedule(loadTemplates);
      } else if (d.kind === 'projects') {
        // 当前项目的名称/路径可能被 AI 改了；被删除时 MainLayout 会清掉选择
        schedule(() => { void load(); });
      }
    }).then((fn) => {
      if (alive) unlisten = fn; else fn();
    }).catch((e) => reportError('订阅 AI 数据变更失败', e));
    return () => {
      alive = false;
      unlisten?.();
      if (timer !== null) window.clearTimeout(timer);
    };
  }, [projectId, load, loadTemplates, editingService]);

  /**
   * 「恢复默认布局」（设置 > 通用）：清库之后由各消费方自己把默认值贴回来。
   *
   * 为什么清了库还要这一步：组件只在挂载时读一次布局，库里那些行没了并不会让已经渲染
   * 出来的分栏改高度；`ResizablePanel` 也只在 `defaultLeftWidth` 这个 prop 变化时才
   * 同步内部尺寸（见它的注释：拖拽期间父组件不改 prop，所以这里 set 一次是安全的）。
   */
  const resetSeq = useLayoutStore(s => s.resetSeq);
  useEffect(() => {
    if (resetSeq === 0) return;   // 0 = 从未重置（首次挂载不走这里）
    setTopPanelHeight(defaultTopPanelHeight());
  }, [resetSeq]);

  // 防抖保存上半区高度：与其余布局键共用 layoutStore 的防抖窗口（原实现各自一份定时器）
  const persistTopPanelHeight = useCallback((h: number) => {
    // 本地状态也要跟上：面板收起时整条展开列会被卸载（PERF-37），重新展开时
    // ResizablePanel 拿 `topPanelHeight` 当初始高度——不跟进就会退回应用启动时的旧值
    setTopPanelHeight(h);
    saveLayout({ [LAYOUT_KEYS.rightPanelTopHeight]: String(h) });
  }, []);

  // 拖拽排序持久化：本地立即重排（回弹动画结束后 UI 无缝衔接，不等后端重拉），
  // 异步写入后端；失败才重载恢复后端顺序
  const handleReorderServices = useCallback((orderedIds: string[]) => {
    const pid = detail?.project?.id;
    if (!pid) return;
    reorderServicesLocal(orderedIds);
    serviceApi.reorderServices(pid, orderedIds).catch(e => {
      reportError('保存服务排序失败', e);
      load();
    });
  }, [detail?.project?.id, reorderServicesLocal, load]);

  const handleReorderTemplates = useCallback((orderedIds: string[]) => {
    setTemplates(prev => {
      const byId = new Map(prev.map(t => [t.id, t]));
      return orderedIds.map(id => byId.get(id)).filter((t): t is ServiceTemplate => !!t);
    });
    serviceApi.reorderServiceTemplates(orderedIds).catch(e => {
      reportError('保存模板排序失败', e);
      loadTemplates();
    });
  }, [loadTemplates]);

  // 执行工具命令：实现见 hooks/useToolCommandRunner.ts（订阅 + 流式输出 + 停止）

  // 从模板添加到当前项目（值拷贝，模板不受影响）
  const handleAddTemplate = async (tpl: ServiceTemplate) => {
    setAddingTemplate(true);
    try {
      await serviceApi.addServiceFromTemplate(projectId, tpl.id);
      showNotification({ title: `已从模板添加「${tpl.name}」` });
      await load();
    } catch (e: unknown) {
      reportError('添加服务失败', e);
    }
    setAddingTemplate(false);
  };

  // 删除模板：先弹确认框（与服务删除流程一致），确认后才执行
  const requestDeleteTemplate = useCallback((tpl: ServiceTemplate) => {
    setDeleteTplTarget({ id: tpl.id, name: tpl.name });
  }, []);

  const confirmDeleteTemplate = useCallback(async () => {
    if (!deleteTplTarget) return;
    setDeletingTpl(true);
    try {
      await serviceApi.deleteServiceTemplate(deleteTplTarget.id);
      if (editingTemplate?.id === deleteTplTarget.id) setEditingTemplate(null);
      loadTemplates();
      showNotification({ variant: 'warning', title: `已删除模板「${deleteTplTarget.name}」` });
    } catch (err) {
      reportError('删除模板失败', err);
    }
    setDeletingTpl(false);
    setDeleteTplTarget(null);
  }, [deleteTplTarget, editingTemplate, loadTemplates]);

  /**
   * 新建服务：用空壳打开右侧面板（与"新建模板"同构——`id` 为空即新建）。
   *
   * 为什么不再用弹窗：那个弹窗只有名称/命令/工作目录三个字段，监听规则与两个展示
   * 开关由后端写死，用户想配全得先把服务建出来、再点开卡片打开**同一个面板**。
   * 两套字段、两套组件，而且"添加用弹窗、编辑用面板"本身就不一致。
   */
  const handleCreateService = useCallback(() => {
    setEditingTemplate(null);
    setEditingService(prev => (prev && prev.id === '' ? null : {
      id: '', project_id: projectId, name: '', command: '', cwd: '',
      // watch_include 的 `*` 与后端默认一致（就一个字符，两边写死不会漂）；
      // watch_exclude 留空 = 交给后端填默认——那套排除规则只该有一个来源
      // 同样留空而不是 '[]'：那是建表默认值。后端把空串与 '[]' 一视同仁（都用 cwd 兜底），
      // 但用户看到空框才知道"这里我还没配"
      watch_paths: '', watch_include: '*', watch_exclude: '',
      // 环境变量留空而不是 '{}'：那串东西既不是 dotenv 格式（KEY=VALUE 每行一条），
      // 也不是"空"——它只是建表时的列默认值。摆进编辑框只会让人以为要填 JSON
      env_vars: '', restart_mode: 0, enabled: true, show_file_tree: false,
      sort_index: 0, tool_commands: '[]',
      boot_enabled: false, boot_order: 0, boot_check: '', boot_required: false,
      boot_credential_mode: 's4u', health_check: '', health_required: true,
    }));
  }, [projectId, setEditingService, setEditingTemplate]);

  /**
   * AI 预填「添加服务」：后端已校验路径与 env 语法，这里只负责把草稿放进
   * 现有的 ServiceEditPanel（右侧抽屉），**不写库**——用户点「保存」才创建。
   *
   * 为什么监听放在本项目组件里：草稿必须落到它所属的项目上。切走再回来时
   * dsh 会话可能已经换了项目，事件里带 `project_id`，不匹配就直接忽略
   * （宁可不弹，也不能把 A 项目的命令预填进 B 项目）。
   */
  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | null = null;
    void listen<ServiceDraftPayload>('mcp-open-service-draft', (ev) => {
      const d = ev.payload;
      if (d.project_id !== projectId) return;
      // 用户正在编辑一个新服务（id 为空）时不要替换面板：新建面板不读草稿，
      // 直接覆盖会把用户尚未保存的输入无声丢掉。已有服务的编辑有草稿保护，可安全切换。
      if (editingService?.id === '') {
        showNotification({
          variant: 'warning',
          title: 'AI 的「添加服务」面板未打开：当前正在编辑新服务，请先保存或关闭',
        });
        return;
      }
      setEditingTemplate(null);
      setEditingService({
        id: '', project_id: d.project_id, name: d.name, command: d.command, cwd: d.cwd,
        watch_paths: d.watch_paths, watch_include: d.watch_include, watch_exclude: d.watch_exclude,
        // AI 按服务判断后下发；旧后端没有这些字段时按安全默认（不重启/不显示目录树/不开浏览器）
        env_vars: d.env_vars, restart_mode: d.restart_mode ?? 0, enabled: true,
        show_file_tree: d.show_file_tree ?? false,
        open_enabled: d.open_enabled ?? false, open_port: d.open_port ?? 0,
        sort_index: 0, tool_commands: '[]',
        build_command: d.build_command ?? '',
        build_timeout_secs: d.build_timeout_secs ?? 600,
        boot_enabled: false, boot_order: 0, boot_check: '', boot_required: false,
        boot_credential_mode: 's4u',
      });
      showNotification({ variant: 'info', title: 'AI 已预填「添加服务」面板，请检查后保存' });
    }).then((fn) => {
      if (alive) unlisten = fn; else fn();
    }).catch((e) => reportError('订阅 AI 添加服务事件失败', e));
    return () => { alive = false; unlisten?.(); };
  }, [projectId, setEditingService, setEditingTemplate, editingService?.id]);

  /**
   * 新建模板：用空壳打开既有的编辑面板。
   *
   * `id` 为空是**约定**——`ServiceEditPanel` 据此走 `createServiceTemplate` 而不是
   * `updateTemplate`（见那边的 handleSave）。模板库此前只能"从服务另存为模板"，
   * 想建一个还没在项目里跑过的配置得先编一个服务出来。
   */
  const handleCreateTemplate = useCallback(() => {
    setEditingService(null);
    // 面板正停在「新建」上（id 为空）时再点一次 → 关闭，与点卡片/服务条目的 toggle 一致。
    //
    // 不能写成 setEditingTemplate(EMPTY_TEMPLATE)：传的是同一个模块级常量，React 用
    // Object.is 比较后**直接跳过更新**——再点会毫无反应（用户反馈过这一点）。
    // 输入不会因此丢：草稿按 id 存，新建的键固定是空 id，重开自动恢复
    setEditingTemplate(prev => (prev && prev.id === '' ? null : EMPTY_TEMPLATE));
  }, [setEditingService, setEditingTemplate]);

  /** 导出模板到 JSON 文件。ids 为空 = 全部导出；单个模板走右键菜单传它自己的 id */
  const handleExportTemplates = useCallback(async (ids: string[] = []) => {
    try {
      // 保存对话框走**后端**（SEC-19）：选中的目录会被记为"用户已确认"，
      // 导出命令据此校验写入路径。前端自弹对话框的话，路径只是 IPC 里的一个字符串，
      // 服务端无从分辨它是不是用户选的
      const path = await pickSaveFile({
        purpose: 'exportTemplates',
        defaultName: ids.length === 1 ? 'nexus-template.json' : 'nexus-templates.json',
      });
      if (!path) return; // 用户取消
      const count = await serviceApi.exportServiceTemplates(path, ids);
      showNotification({ title: `已导出 ${count} 个模板`, description: path, duration: 4000 });
    } catch (e: unknown) {
      reportError('导出模板失败', e);
    }
  }, []);

  /** 从 JSON 文件导入模板：重名自动改名、工具按名字匹配本机工具库 */
  const handleImportTemplates = useCallback(async () => {
    try {
      // 必须走后端原生对话框：选中的目录会被记为“用户已确认”，导入命令才能过白名单；
      // 前端自己弹框拿到的路径经 IPC 回传，服务端分辨不出它是不是用户刚选的（SEC-19）。
      const selected = await pickOpenFile({ purpose: 'importTemplates' });
      if (!selected) return; // 用户取消
      const res = await serviceApi.importServiceTemplates(selected);
      loadTemplates();
      // 如实说明发生了什么。尤其后两类——不说清楚，用户只会看到"导入了但用不了"
      // （模板的目录是导出方机器上的路径；工具名在本机工具库里没有）
      const notes: string[] = [];
      if (res.duplicated > 0) notes.push(`${res.duplicated} 个与现有模板同名（未改名）`);
      if (res.missing_tools.length > 0) notes.push(`本机没有这些工具、未绑定：${res.missing_tools.join('、')}`);
      if (res.missing_dirs.length > 0) notes.push(`工作目录在本机不存在：${res.missing_dirs.join('、')}`);
      showNotification({
        variant: notes.length > 0 ? 'warning' : 'success',
        title: `已导入 ${res.imported} 个模板`,
        description: notes.length > 0 ? notes.join('；') : undefined,
        duration: notes.length > 0 ? 6000 : 3000,
      });
    } catch (e: unknown) {
      reportError('导入模板失败', e);
    }
  }, [loadTemplates]);

  // 打开服务/模板编辑面板（互斥：同一时间只开一个）
  const openServiceEdit = useCallback((svc: Service) => {
    setEditingTemplate(null);
    setEditingService(prev => prev?.id === svc.id ? null : svc);
    // 两个 setter 都是 useState 的稳定引用（React 保证身份不变），进依赖不会导致重建
  }, [setEditingTemplate, setEditingService]);
  // 与服务卡片一致：再次点击正在编辑的模板 → 关闭面板
  const openTemplateEdit = useCallback((tpl: ServiceTemplate) => {
    setEditingService(null);
    setEditingTemplate(prev => prev?.id === tpl.id ? null : tpl);
  }, [setEditingService, setEditingTemplate]);

  // 失败态必须与"加载中"分开（UX-17）：原实现把 detail 为 null 一律当成加载中，
  // 加载失败后主区域就**永远**停在"加载中…"（原因只在 8 秒后消失的 toast 里出现过一次）。
  // 这里给出持久的原因 + 重试入口，用户不必猜也不必重开应用
  if (!detail && loadError) {
    return (
      <div className="flex flex-col items-center justify-center h-full gap-3 text-[12px]">
        <p className="text-nexus-error">项目详情加载失败</p>
        <p className="text-nexus-muted max-w-[420px] text-center break-all">{loadError}</p>
        <button
          className="px-3 py-1.5 text-[12px] bg-nexus-accent/15 text-nexus-accent rounded-md hover:bg-nexus-accent/25 font-medium"
          onClick={() => void load()}
        >重试</button>
      </div>
    );
  }

  const project = detail?.project ?? null;
  // 服务列表来自 hook 的单一来源（svcCacheStore），不再从 detail 里取（ARCH-7 ③）。
  //
  // 这里**不再**在 detail 为 null 时整片 return「加载中…」（UX-18）：那样会把服务列、
  // 模板库连同主区一起卸载再挂载，切一次项目界面就闪一下（实测三帧：旧项目的服务 →
  // 「暂无服务」→「加载中…」）。这两块跟"哪个项目"无关，不该跟着消失；
  // `detail` 为 null 只影响真正依赖它的地方：主区空状态位、服务列表、启动/停止按钮。

  return (
    <div className="h-full bg-nexus-editor flex relative overflow-hidden">
      {/* 主区域：代码查看器 / 空状态。
          padding 补偿服务列宽度（瞬时变化，日志只 reflow 一次而非动画期间每帧 reflow） */}
      {/* paddingBottom 由搜索面板的 CSS 变量驱动（`--nexus-search-panel-h`，见 SearchResultPanel）：
          面板贴底时给它让出同高的空间，否则滚到底的最后几行永远被盖住。
          水平方向的让位（pr-*，给服务列）早就在做了，这里补上垂直方向。
          absolute 定位相对的是 padding box，所以面板自己仍然贴着容器底边 */}
      <div
        ref={mainContentRef}
        className={`flex-1 flex flex-col overflow-hidden relative ${servicePanelCollapsed ? 'pr-[32px]' : 'pr-[360px]'}`}
        style={{ paddingBottom: 'var(--nexus-search-panel-h, 0px)' }}
      >
        {/* 分支宿主：key 随分支变化（见 branchKey 的说明）。它同时是一个 flex 容器，
            因为日志视图用 `h-full`、编辑区用 `flex-1`，两者都要求父级有确定高度 */}
        <div
          key={branchKey}
          ref={branchHostRef}
          className="flex-1 min-h-0 min-w-0 flex flex-col overflow-hidden"
        >
          {/* ErrorBoundary：CodeMirror/各查看器任何渲染异常都不击穿应用白屏。
              key 随内容变化 → 出错后切文件/日志即自动重置（新内容重试） */}
          <ErrorBoundary key={branchKey}>
            {viewingLog ? (
              <LogViewer
                serviceKey={viewingLog}
                serviceName={services.find(s => s.id === viewingLog)?.name}
                fill
                onClose={() => setViewingLog(null)}
              />
            ) : activeTab ? (
              <>
                <EditorTabs />
                <div className="flex-1 overflow-hidden">
                  {activeTab.viewerType === 'image' ? (
                    <ImageViewer path={activeTab.path} name={activeTab.name} />
                  ) : activeTab.viewerType === 'hex' ? (
                    <HexViewer path={activeTab.path} />
                  ) : activeTab.viewerType === 'jar' ? (
                    <JarViewer path={activeTab.path} />
                  ) : activeTab.viewerType === 'pdf' ? (
                    <Suspense fallback={<div className="h-full bg-nexus-bg" />}>
                      <PdfViewer path={activeTab.path} name={activeTab.name} />
                    </Suspense>
                  ) : activeTab.viewerType === 'docx' ? (
                    <Suspense fallback={<div className="h-full bg-nexus-bg" />}>
                      <DocxViewer path={activeTab.path} name={activeTab.name} />
                    </Suspense>
                  ) : activeTab.viewerType === 'doc-fallback' ? (
                    <DocFallback path={activeTab.path} name={activeTab.name} />
                  ) : mdPreviewOnThisTab ? (
                    // Markdown 预览：内容取 store 里的当前文本（含未保存的编辑）——
                    // 预览要从正在编辑的内容渲染，而不是磁盘上的旧版本
                    <Suspense fallback={<div className="h-full bg-nexus-bg" />}>
                      <MarkdownPreview filePath={activeTab.path} />
                    </Suspense>
                  ) : (
                    // fallback 用编辑器自身的底色占位：chunk 从本地盘加载（几十 ms），
                    // 空白会让"打开文件"看起来像闪了一下
                    <Suspense fallback={<div className="h-full bg-nexus-bg" />}>
                      <CodeViewer
                        filePath={activeTab.path}
                        editable={!activeTab.readonly}
                        onChange={(content) => useEditorStore.getState().updateDraft(content)}
                      />
                    </Suspense>
                  )}
                </div>
              </>
            ) : project ? (
              <EmptyState name={project.name} path={project.path} />
            ) : (
              // 详情在途：只让主区显示加载态（原先是整片 "加载中…"，见上方 UX-18 的说明）
              <div className="flex-1 flex items-center justify-center text-[12px] text-nexus-muted">
                加载中…
              </div>
            )}
          </ErrorBoundary>
        </div>

        {editingService && (
          <ServiceEditPanel
            // 带前缀：分支宿主的 key 可能是同一个服务 id（日志开着时），不加前缀会撞名
            key={`svc-${editingService.id}`}
            service={editingService}
            onSave={async () => { await load(); setEditingService(null); }}
            onSavedAsTemplate={loadTemplates}
            // 标题栏（服务名 + 关闭）：此前服务面板没有标题栏，退出只能靠"再点一次卡片"
            // 这个隐蔽操作——用户问过"点开了怎么关"。
            // 新建时 name 是空的，得给个说法，否则标题栏只剩一个 ✕
            title={editingService.id ? editingService.name : '添加服务'}
            onClose={() => setEditingService(null)}
            // 工作目录为空时，「选择工作目录」从项目根开始（新建服务最常见的落点）
            projectPath={project?.path}
            // 面板右侧偏移 = 服务列宽（absolute 覆盖需让位）
            rightOffset={servicePanelCollapsed ? 32 : 360}
          />
        )}

        {editingTemplate && (
          <ServiceEditPanel
            key={`tpl-${editingTemplate.id}`}
            service={editingTemplate}
            mode="template"
            title="编辑模板"
            onSave={async () => { await loadTemplates(); setEditingTemplate(null); }}
            onClose={() => setEditingTemplate(null)}
            rightOffset={servicePanelCollapsed ? 32 : 360}
          />
        )}

        {/* 底部搜索结果面板（浮层覆盖编辑器，不挤压其高度）；右侧让位服务列宽度；
            日志视图打开时让位（日志优先完整显示，搜索面板等同被挡住，关日志后恢复） */}
        {/* key = 项目 id：搜索面板的查询词与结果是**本项目内**的东西（它的根目录是
            本项目某个服务的工作目录），切项目即作废。原先靠"整个主区域随 detail 卸载"
            顺带重置，现在主区域不再卸载了（UX-18），就把它显式写出来，免得切项目后
            面板还挂着上一个项目的命中结果（点开会被文件白名单拒绝） */}
        <SearchResultPanel
          key={projectId}
          rightOffset={servicePanelCollapsed ? 32 : 360}
          blocked={!!viewingLog}
        />
      </div>

      {/* 右侧面板：服务列表（上）+ 模板库（下），可收缩 */}
      <ServicePanel
        services={services}
        servicesLoading={servicesLoading}
        collapsed={servicePanelCollapsed}
        onToggle={() => { onToggleServicePanel(); setEditingService(null); setEditingTemplate(null); }}
        onOpenKnowledge={() => setKnowledgeOpen(true)}
        splitPanel={{
          bottom: <TemplateSection
            templates={templates}
            busy={addingTemplate}
            editingId={editingTemplate?.id ?? null}
            onEdit={openTemplateEdit}
            onAdd={handleAddTemplate}
            onRequestDelete={requestDeleteTemplate}
            onReorderTemplates={handleReorderTemplates}
            onCreate={handleCreateTemplate}
            onImport={() => { void handleImportTemplates(); }}
            onExportAll={() => { void handleExportTemplates(); }}
            onExportOne={tpl => { void handleExportTemplates([tpl.id]); }}
          />,
          topHeight: topPanelHeight,
          topMaxHeight: topPanelMaxHeight,
          onResize: persistTopPanelHeight,
        }}
        editingService={editingService}
        onEditService={openServiceEdit}
        isServiceRunning={isServiceRunning}
        failedInfoOf={failedInfoOf}
        followedLogOf={followedLogOf}
        runningInfoOf={runningInfoOf}
        setDeleteSvcTarget={setDeleteSvcTarget}
        // 改名自 setShowAddServiceModal：添加服务不再是"开个弹窗"，而是打开右侧编辑面板
        onCreateService={handleCreateService}
        handleStartAll={handleStartAll}
        handleStopAll={handleStopAll}
        handleViewLog={(svc) => {
          handleViewLog(svc);
          setEditingService(null);
          setEditingTemplate(null);
        }}
        handleRunToolCommand={handleRunToolCommand}
        handleReorderServices={handleReorderServices}
        loading={loading}
        load={load}
      />

      {/* 项目知识库：AI 跨会话积累的项目事实；用户在这里查看/纠正/删除 */}
      <ProjectKnowledgeModal
        open={knowledgeOpen}
        projectId={projectId}
        projectName={project?.name ?? ''}
        onClose={() => setKnowledgeOpen(false)}
      />

      {/* Modals（"添加服务"不再是弹窗：改用右侧 ServiceEditPanel，与编辑服务、
          新建模板同一套表单——弹窗那份只有三个字段，配全还得再开一次面板） */}
      <Modal open={!!deleteSvcTarget} title="确认删除" onClose={() => setDeleteSvcTarget(null)}>
        <div className="space-y-4">
          <p className="text-[13px] text-nexus-text">
            确定要删除服务 <span className="text-nexus-warning font-medium">「{deleteSvcTarget?.name}」</span> 吗？
          </p>
          <p className="text-[12px] text-nexus-muted">正在运行的服务会先被停止。此操作不可撤销。</p>
          <div className="flex items-center justify-end gap-2">
            <button
              className="px-4 py-1.5 text-[12px] text-nexus-text-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
              onClick={() => setDeleteSvcTarget(null)}
            >取消</button>
            <button
              className="px-5 py-1.5 text-[13px] bg-nexus-error text-white rounded hover:bg-nexus-error/80 disabled:opacity-40"
              disabled={deleting}
              onClick={handleDeleteService}
            >{deleting ? '删除中…' : '确认删除'}</button>
          </div>
        </div>
      </Modal>

      {/* 删除模板确认（与服务删除同款；模板是值拷贝，不影响已添加的项目服务） */}
      <Modal open={!!deleteTplTarget} title="确认删除" onClose={() => setDeleteTplTarget(null)}>
        <div className="space-y-4">
          <p className="text-[13px] text-nexus-text">
            确定要删除模板 <span className="text-nexus-warning font-medium">「{deleteTplTarget?.name}」</span> 吗？
          </p>
          <p className="text-[12px] text-nexus-muted">此操作不可撤销，已从该模板添加的项目服务不受影响。</p>
          <div className="flex items-center justify-end gap-2">
            <button
              className="px-4 py-1.5 text-[12px] text-nexus-text-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
              onClick={() => setDeleteTplTarget(null)}
            >取消</button>
            <button
              className="px-5 py-1.5 text-[13px] bg-nexus-error text-white rounded hover:bg-nexus-error/80 disabled:opacity-40"
              disabled={deletingTpl}
              onClick={confirmDeleteTemplate}
            >{deletingTpl ? '删除中…' : '确认删除'}</button>
          </div>
        </div>
      </Modal>
    </div>
  );
}

// ── 子组件 ────────────────────────────────────────────────

function EmptyState({ name, path }: { name: string; path: string }) {
  return (
    <div className="flex-1 flex items-center justify-center">
      <div className="text-center space-y-2">
        <span className="text-[48px] opacity-[0.06] select-none font-extralight">N</span>
        <p className="text-[12px] text-nexus-text-muted">{name}</p>
        <p className="text-[13px] text-nexus-muted">{path}</p>
      </div>
    </div>
  );
}

interface ServicePanelProps {
  services: Service[];
  /** 服务列表还没到：空列表显示加载态而不是「暂无服务」（UX-18） */
  servicesLoading: boolean;
  collapsed: boolean;
  onToggle: () => void;
  /** 右侧面板上下分栏配置 */
  splitPanel: SplitPanel;
  editingService: Service | null;
  /** 点击服务卡片（父组件处理互斥，关闭模板编辑面板） */
  onEditService: (svc: Service) => void;
  isServiceRunning: (svc: Service) => boolean;
  failedInfoOf: (svc: Service) => FailedService | null;
  /** 该服务正在跟随的日志文件（null = 没在跟随） */
  followedLogOf: (svc: Service) => string | null;
  /** 该服务的运行详情（阶段 / 监听端口）；null = 未运行 */
  runningInfoOf: (svc: Service) => RunningService | null;
  setDeleteSvcTarget: (target: { id: string; name: string } | null) => void;
  /** 新建服务（打开右侧编辑面板，空 id 即新建） */
  onCreateService: () => void;
  handleStartAll: () => void;
  handleStopAll: () => void;
  handleViewLog: (svc: Service) => void;
  handleRunToolCommand: (serviceId: string, commandId: string, commandName: string) => void;
  /** 服务卡片拖拽排序持久化 */
  handleReorderServices: (orderedIds: string[]) => void;
  loading: Record<string, boolean>;
  load: () => void;
  /** 打开项目知识库面板（查看/纠正 AI 积累的项目事实） */
  onOpenKnowledge: () => void;
}

function ServicePanel({
  services, servicesLoading, collapsed, onToggle, splitPanel, editingService, onEditService,
  isServiceRunning, failedInfoOf, followedLogOf, runningInfoOf, setDeleteSvcTarget,
  onCreateService, handleStartAll, handleStopAll, handleViewLog,
  handleRunToolCommand, handleReorderServices, loading, load, onOpenKnowledge,
}: ServicePanelProps) {
  return (
    <div className={`absolute right-0 top-0 bottom-0 z-10 flex flex-col flex-shrink-0 overflow-hidden bg-nexus-surface border-l border-nexus-border ${
      collapsed ? 'w-[32px]' : 'w-[360px]'
    }`}>
      {/* 折叠条（32px）：**只在收起时挂载**。
          原先两个视图都常驻、靠 `opacity` 过渡切换，代价是展开时它会在 200ms 里淡出——
          而它是个纵向 flex 容器的子项（stretch），宽度被拉到 360px，于是那一排居中的
          图标（展开箭头 / AI / 服务圆点）正好闪在展开内容的**正中间**，看起来像一层鬼影。
          收起侧本来就没有动画可言（面板宽度直接跳到 32px），删掉过渡不损失什么。 */}
      {collapsed && (
        <CollapsedView
          services={services}
          isServiceRunning={isServiceRunning}
          failedInfoOf={failedInfoOf}
          followedLogOf={followedLogOf}
          onToggle={onToggle}
          onViewLog={handleViewLog}
          onRunToolCommand={handleRunToolCommand}
          load={load}
          onOpenKnowledge={onOpenKnowledge}
        />
      )}
      {/* 展开内容：**收起时整块不挂载**（PERF-37）。
          原先两个视图都常驻、只靠 CSS 藏一个：面板收起后整份服务卡片列表（每张卡一个
          `useSortable`、外加模板库）仍完整渲染，并跟着每次服务状态/日志轮询重渲——
          用户看不见它们，CPU 却照付。

          两处有意付出的代价，写在这里免得后来者当成 bug：
          ① 展开动画没了：原先收起时用 `translate-x-full` 向右滑出（GPU 合成，不触发
             reflow），条件渲染下没有"滑出"可言——这是取舍：省掉一整棵子树的渲染与
             dnd-kit 注册，比一段 200ms 的动画值。两个视图至此都是"直接切"，不再有过渡。
          ② dnd-kit 的注册时机变了：收起→展开会重新注册排序节点（`useSortable` 随卡片
             一起挂载）。拖拽排序因此只在展开态可用——收起态本来也没有可拖的卡片。
          ③ 上下分栏的高度不丢：它由 ResizablePanel 的 `defaultLeftWidth` 提供，而那个值
             来自 ProjectDetail 的 topPanelHeight（见 persistTopPanelHeight 的说明）。 */}
      {!collapsed && (
        <div className="absolute left-0 top-0 bottom-0 w-[360px]">
          <ExpandedView
            services={services}
            servicesLoading={servicesLoading}
            splitPanel={splitPanel}
            editingService={editingService}
            onEditService={onEditService}
            isServiceRunning={isServiceRunning}
            failedInfoOf={failedInfoOf}
            followedLogOf={followedLogOf}
            runningInfoOf={runningInfoOf}
            setDeleteSvcTarget={setDeleteSvcTarget}
            onCreateService={onCreateService}
            handleStartAll={handleStartAll}
            handleStopAll={handleStopAll}
            handleViewLog={handleViewLog}
            handleRunToolCommand={handleRunToolCommand}
            handleReorderServices={handleReorderServices}
            loading={loading}
            load={load}
            onToggle={onToggle}
            onOpenKnowledge={onOpenKnowledge}
          />
        </div>
      )}
    </div>
  );
}

function CollapsedView({
  services, isServiceRunning, failedInfoOf, followedLogOf, onToggle, onViewLog, onRunToolCommand, load,
  onOpenKnowledge,
}: {
  services: Service[];
  isServiceRunning: (svc: Service) => boolean;
  failedInfoOf: (svc: Service) => FailedService | null;
  /** 该服务正在跟随的日志文件（null = 没在跟随） */
  followedLogOf: (svc: Service) => string | null;
  onToggle: () => void;
  /** 收起态直接查看服务日志（不展开列） */
  onViewLog: (svc: Service) => void;
  /** 工具命令：输出弹窗由 ProjectDetail 顶层渲染，与面板收起与否无关 */
  onRunToolCommand: (serviceId: string, commandId: string, commandName: string) => void;
  /** 动作完成后刷新服务列表（与展开态同一个 load：它写的是共享的 svcCacheStore） */
  load: () => void;
  /** 打开项目知识库面板（收起态也要有入口，与展开态头部一致） */
  onOpenKnowledge: () => void;
}) {
  // 图标亮 = 本项目的 AI 会话活跃（判据见 selectAiRunningHere）；
  // 选中底色只表示「面板展开」：面板收起时会话照跑，此时只亮不选中（同满足两态会像被按下的开关）
  const aiRunning = useAiStore(selectAiRunningHere);
  /** 面板是否真的显示（安装进度会强制撑开面板，与 RestartConfirm 判定同源） */
  const aiPanelVisible = useAiStore(selectAiPanelVisible);
  /** dsh 有新版本：红点挂在 AI 开关上，面板收起也能看到 */
  const dshUpdateVersion = useDshUpdateStore(selectDshUpdateVersion);
  const toggleAi = () => useAiStore.getState().togglePanel();

  /** 右键菜单指向的服务（null = 菜单没开） */
  const [menu, setMenu] = useState<{ id: string; x: number; y: number } | null>(null);
  // 动作与展开态的服务卡片共用一份实现（见 useServiceActions 的说明）
  const { isBusy, actionOf, runAction, unfollowLog } = useServiceActions(load);
  // 服务对象与工具绑定都现查、不快照：菜单可能开着好几秒，期间 services 会重新加载
  const menuSvc = menu ? services.find(s => s.id === menu.id) : undefined;
  // 菜单指向的服务是否有可看的日志（构建中面板打开过即有）：没有就不给「查看日志」
  const menuHasLogs = useLogStore(s => (menu ? (s.logs[menu.id]?.length ?? 0) > 0 : false));
  const boundToolId = useToolStore(s => (menu ? s.bindings[menu.id] : undefined));
  const openTools = useToolStore(s => s.openTools);
  const boundTool = openTools.find(t => t.id === boundToolId);
  const menuCommands = useMemo(
    () => (menuSvc ? parseToolCommands(menuSvc.tool_commands) : []),
    [menuSvc],
  );
  return (
    <div className="flex flex-col h-full w-full">
      {/* 顶部：展开服务列表在上，AI 开关在它下方（收起态依旧可点） */}
      <div className="flex flex-col items-center py-1 gap-0.5 flex-shrink-0 border-b border-nexus-border/40">
        <button
          className="w-6 h-6 flex items-center justify-center rounded-md text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/40 transition-colors"
          title="展开服务列表"
          onClick={onToggle}
        >
          <PanelToggleIcon size={13} />
        </button>
        <button
          className={'relative w-6 h-6 flex items-center justify-center rounded-md transition-colors ' + (
            aiPanelVisible ? 'text-nexus-accent bg-nexus-accent/15'
            : aiRunning ? 'text-nexus-accent hover:bg-nexus-hover/40'
            : 'text-nexus-muted hover:bg-nexus-hover/40 hover:text-nexus-text'
          )}
          title={`${aiRunning ? `AI 助手（运行中）${aiPanelVisible ? ' · 点击隐藏' : ' · 点击显示'}` : 'AI 助手（未运行）'}${dshUpdateVersion ? ` · dsh 有新版本 ${formatDshVersion(dshUpdateVersion)}` : ''}`}
          onClick={toggleAi}
        >
          <RobotIcon size={13} />
          {dshUpdateVersion && (
            <span className="absolute top-0.5 right-0.5 w-1.5 h-1.5 rounded-full bg-nexus-warning" aria-hidden />
          )}
        </button>
        {/* 项目知识库：收起态也保留入口（与展开态服务区头部的按钮同一个面板） */}
        <button
          className="w-6 h-6 flex items-center justify-center rounded-md text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/40 transition-colors"
          title="项目知识库（AI 积累的项目事实，可查看/纠正）"
          onClick={onOpenKnowledge}
        >
          <svg width="13" height="13" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round">
            <path d="M7 3.5C5.5 2.5 3.2 2.3 1.5 3.1V11c1.7-.8 4-.6 5.5.4 1.5-1 3.8-1.2 5.5-.4V3.1C10.8 2.3 8.5 2.5 7 3.5z" />
            <path d="M7 3.5V11.4" />
          </svg>
        </button>
      </div>

      {/* 服务日志入口：运行/失败的服务点击直接打开日志面板（无需展开列）。
          状态点同时充当运行指示与可点区域 */}
      <div className="flex-1 flex flex-col items-center gap-1 overflow-y-auto py-2">
        {services.map(svc => {
          const running = isServiceRunning(svc);
          const failure = failedInfoOf(svc);
          const clickable = running || failure !== null; // 停止的服务无日志可看
          return (
            <button
              key={svc.id}
              // 与展开态的服务卡片同一个属性名：两处都靠它标识"这一格是哪个服务"
              data-service-id={svc.id}
              // 不用 HTML `disabled`：disabled 的按钮连右键事件都不会派发，未运行的服务
              // 就彻底够不着（构建中「停止构建」只能走右键菜单）。改成 aria-disabled
              // 表达状态，点击在处理器里按 clickable 拦截。
              aria-disabled={!clickable}
              onClick={() => { if (clickable) onViewLog(svc); }}
              // 右键菜单与展开态的服务卡片同一份（ServiceContextMenu 的前几组）
              onContextMenu={e => {
                e.preventDefault();
                e.stopPropagation();
                setMenu({ id: svc.id, x: e.clientX, y: e.clientY });
              }}
              className={`w-6 h-6 rounded-md flex items-center justify-center flex-shrink-0 transition-colors ${
                clickable ? 'hover:bg-nexus-accent/20 cursor-pointer' : 'cursor-default'
              }`}
              title={`${svc.name}${running ? '（运行中）' : failure ? `（${failureLabel(failure)}）` : '（未运行）'}${svc.boot_enabled ? ' · 开机启动' : ''}${failure?.port_conflict ? `\n${portConflictSummary(failure.port_conflict)}` : ''}${clickable ? ' · 点击查看日志' : ''}
右键：启停 / 重启、工具、打开位置`}
            >
              <span className={`w-[8px] h-[8px] rounded-full flex-shrink-0 ${
                running ? 'bg-nexus-success' : failure ? 'bg-nexus-error' : 'bg-nexus-muted/25'
              } ${svc.boot_enabled ? 'ring-1 ring-nexus-accent/60 ring-offset-1 ring-offset-nexus-bg' : ''}`} />
            </button>
          );
        })}
      </div>

      {/* 右键菜单：与展开态的卡片共用同一份，唯独**不传 onDelete**——收起态只有 24px 圆点，
          删除这种破坏性操作挂在这里误触代价太高（其余条目都保留：收起态恰恰是最需要它们的场景）。
          Portal 到 body：服务面板有 transform 容器（展开内容用 translate-x 滑出），
          fixed 定位的菜单留在其内会以它为包含块，坐标错位被裁剪而不可见 */}
      {menu && menuSvc && createPortal(
        <ServiceContextMenu
          x={menu.x}
          y={menu.y}
          cwd={menuSvc.cwd}
          running={isServiceRunning(menuSvc)}
          failed={failedInfoOf(menuSvc) !== null}
          followedLog={followedLogOf(menuSvc)}
          openToolName={boundTool?.name ?? null}
          toolCommands={menuCommands}
          busy={isBusy(menuSvc.id)}
          // 有日志可看（运行/失败/构建中/缓存过日志）才给入口，与展开态卡片同口径；
          // 普通启动进行中不算（那时日志按钮会在启动瞬间闪一下）
          onViewLog={isServiceRunning(menuSvc) || failedInfoOf(menuSvc) !== null
            || actionOf(menuSvc.id) === 'buildStart' || actionOf(menuSvc.id) === 'buildRestart'
            || menuHasLogs
            ? () => onViewLog(menuSvc)
            : undefined}
          onStart={() => void runAction(menuSvc, 'start')}
          onStop={() => void runAction(menuSvc, 'stop')}
          onRestart={() => void runAction(menuSvc, 'restart')}
          // 构建并重启：与展开态卡片同口径（运行中 + 配置了构建命令）
          onBuildRestart={isServiceRunning(menuSvc) && (menuSvc.build_command ?? '').trim() !== ''
            ? () => void runAction(menuSvc, 'buildRestart')
            : undefined}
          // 构建并启动：与展开态卡片同口径（未运行 + 配置了构建命令）；不自动打开日志
          onBuildStart={!isServiceRunning(menuSvc) && (menuSvc.build_command ?? '').trim() !== ''
            ? () => void runAction(menuSvc, 'buildStart')
            : undefined}
          onOpenWithTool={() => { void openToolsApi.openWith(menuSvc.id).catch(e => reportError('用工具打开失败', e)); }}
          onOpenInExplorer={() => void openInExplorer(menuSvc.cwd)}
          onOpenTerminal={() => void openTerminal(menuSvc.cwd)}
          onRunCommand={cmd => onRunToolCommand(menuSvc.id, cmd.id, cmd.name)}
          onUnfollowLog={() => void unfollowLog(menuSvc)}
          onClose={() => setMenu(null)}
        />,
        document.body,
      )}
    </div>
  );
}

/** 右侧面板上下分栏配置：bottom 为下半区模板库内容，topHeight 为上半区（项目服务）高度 */
interface SplitPanel {
  bottom: React.ReactNode;
  topHeight: number;
  topMaxHeight: number;
  onResize: (h: number) => void;
}

interface ExpandedViewProps {
  services: Service[];
  /** 服务列表还没到（见 servicesLoading 的说明） */
  servicesLoading: boolean;
  splitPanel: SplitPanel;
  editingService: Service | null;
  /** 点击服务卡片（父组件处理互斥，关闭模板编辑面板） */
  onEditService: (svc: Service) => void;
  isServiceRunning: (svc: Service) => boolean;
  failedInfoOf: (svc: Service) => FailedService | null;
  /** 该服务正在跟随的日志文件（null = 没在跟随） */
  followedLogOf: (svc: Service) => string | null;
  /** 该服务的运行详情（阶段 / 监听端口）；null = 未运行 */
  runningInfoOf: (svc: Service) => RunningService | null;
  setDeleteSvcTarget: (target: { id: string; name: string } | null) => void;
  /** 新建服务（打开右侧编辑面板，空 id 即新建） */
  onCreateService: () => void;
  handleStartAll: () => void;
  handleStopAll: () => void;
  handleViewLog: (svc: Service) => void;
  handleRunToolCommand: (serviceId: string, commandId: string, commandName: string) => void;
  /** 服务卡片拖拽排序持久化 */
  handleReorderServices: (orderedIds: string[]) => void;
  loading: Record<string, boolean>;
  load: () => void;
  onToggle: () => void;
  onOpenKnowledge: () => void;
}

function ExpandedView({
  services, servicesLoading, splitPanel, editingService, onEditService, isServiceRunning, failedInfoOf,
  followedLogOf, runningInfoOf, setDeleteSvcTarget, onCreateService,
  handleStartAll, handleStopAll, handleViewLog, handleRunToolCommand,
  handleReorderServices,
  loading, load, onToggle, onOpenKnowledge,
}: ExpandedViewProps) {
  return (
    <ResizablePanel
      direction="vertical"
      left={
        <ServiceSection
          services={services}
          servicesLoading={servicesLoading}
          editingService={editingService}
          onEditService={onEditService}
          isServiceRunning={isServiceRunning}
          failedInfoOf={failedInfoOf}
          followedLogOf={followedLogOf}
          runningInfoOf={runningInfoOf}
          setDeleteSvcTarget={setDeleteSvcTarget}
          onCreateService={onCreateService}
          handleStartAll={handleStartAll}
          handleStopAll={handleStopAll}
          handleViewLog={handleViewLog}
          handleRunToolCommand={handleRunToolCommand}
          handleReorderServices={handleReorderServices}
          loading={loading}
          load={load}
          onToggle={onToggle}
          onOpenKnowledge={onOpenKnowledge}
        />
      }
      right={splitPanel.bottom}
      defaultLeftWidth={splitPanel.topHeight}
      minWidth={96}
      maxWidth={splitPanel.topMaxHeight}
      onResize={splitPanel.onResize}
    />
  );
}

interface ServiceSectionProps {
  services: Service[];
  /** 详情未到：空列表显示加载态而不是「暂无服务」，启动/停止按钮也不可用（见 UX-18） */
  servicesLoading: boolean;
  editingService: Service | null;
  /** 点击服务卡片（父组件处理互斥，关闭模板编辑面板） */
  onEditService: (svc: Service) => void;
  isServiceRunning: (svc: Service) => boolean;
  failedInfoOf: (svc: Service) => FailedService | null;
  /** 该服务正在跟随的日志文件（null = 没在跟随） */
  followedLogOf: (svc: Service) => string | null;
  /** 该服务的运行详情（阶段 / 监听端口）；null = 未运行 */
  runningInfoOf: (svc: Service) => RunningService | null;
  setDeleteSvcTarget: (target: { id: string; name: string } | null) => void;
  /** 新建服务（打开右侧编辑面板，空 id 即新建） */
  onCreateService: () => void;
  handleStartAll: () => void;
  handleStopAll: () => void;
  handleViewLog: (svc: Service) => void;
  handleRunToolCommand: (serviceId: string, commandId: string, commandName: string) => void;
  /** 服务卡片拖拽排序持久化 */
  handleReorderServices: (orderedIds: string[]) => void;
  loading: Record<string, boolean>;
  load: () => void;
  onToggle: () => void;
  /** 打开项目知识库面板（查看/纠正 AI 积累的项目事实） */
  onOpenKnowledge: () => void;
}

function ServiceSection({
  services, servicesLoading, editingService, onEditService,
  isServiceRunning, failedInfoOf, followedLogOf, runningInfoOf,
  setDeleteSvcTarget, onCreateService,
  handleStartAll, handleStopAll, handleViewLog, handleRunToolCommand,
  handleReorderServices, loading, load, onToggle, onOpenKnowledge,
}: ServiceSectionProps) {
  // 图标亮 = 本项目的 AI 会话活跃（进程归属判别见 CollapsedView 说明）；
  // 选中底色只在面板展开时给，收起时会话照跑但只亮不选中
  const aiRunning = useAiStore(selectAiRunningHere);
  const aiPanelVisible = useAiStore(selectAiPanelVisible);
  /** dsh 有新版本：红点挂在 AI 开关上，面板收起也能看到 */
  const dshUpdateVersion = useDshUpdateStore(selectDshUpdateVersion);
  const toggleAi = () => useAiStore.getState().togglePanel();
  // dnd-kit 拖拽排序：长按 250ms 激活（delay 期间移动超过 5px 则取消，视为普通点击），
  // 快速点击照常打开编辑面板
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { delay: 250, tolerance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  const handleDragEnd = useCallback((event: DragEndEvent) => {
    const { active, over } = event;
    if (!over || active.id === over.id) return;
    const oldIndex = services.findIndex(s => s.id === active.id);
    const newIndex = services.findIndex(s => s.id === over.id);
    if (oldIndex === -1 || newIndex === -1) return;
    handleReorderServices(arrayMove(services, oldIndex, newIndex).map(s => s.id));
  }, [services, handleReorderServices]);
  return (
    <div className="flex flex-col h-full">
      {/* 头部 */}
      <div className="flex items-center justify-between px-4 h-[42px] border-b border-nexus-border flex-shrink-0">
        <div className="flex items-center gap-2 min-w-0">
          <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3" className="text-nexus-muted flex-shrink-0">
            <rect x="1.5" y="1.5" width="11" height="11" rx="2"/><line x1="5" y1="5" x2="9" y2="5"/><line x1="5" y1="7" x2="9" y2="7"/><line x1="5" y1="9" x2="7" y2="9"/>
          </svg>
          <span className="text-[13px] text-nexus-text font-medium truncate">项目服务</span>
          {services.some(s => s.boot_enabled) && (
            <span
              className="text-[10px] leading-[15px] px-1.5 rounded-full bg-nexus-accent/10 text-nexus-accent flex-shrink-0"
              title={`S4U ${services.filter(s => s.boot_enabled && s.boot_credential_mode === 's4u').length} 个 · 保存密码 ${services.filter(s => s.boot_enabled && s.boot_credential_mode === 'password').length} 个（设置 > 服务开机启动）`}
            >{services.filter(s => s.boot_enabled).length} 个开机启动</span>
          )}
        </div>
        <div className="flex items-center gap-1">
          <button
            className={'relative p-1.5 rounded-md flex-shrink-0 transition-colors ' + (
              aiPanelVisible ? 'text-nexus-accent bg-nexus-accent/15'
              : aiRunning ? 'text-nexus-accent hover:bg-nexus-hover/50'
              : 'text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/50'
            )}
            title={`${aiRunning ? `AI 助手（运行中）${aiPanelVisible ? ' · 点击隐藏' : ' · 点击显示'}` : 'AI 助手（未运行）'}${dshUpdateVersion ? ` · dsh 有新版本 ${formatDshVersion(dshUpdateVersion)}` : ''}`}
            onClick={toggleAi}
          >
            <RobotIcon size={15} />
            {dshUpdateVersion && (
              <span className="absolute top-0.5 right-0.5 w-1.5 h-1.5 rounded-full bg-nexus-warning" aria-hidden />
            )}
          </button>
          <button
            className="p-1.5 text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50 flex-shrink-0"
            title="项目知识库（AI 积累的项目事实，可查看/纠正）"
            onClick={onOpenKnowledge}
          >
            {/* 打开的书：比书签更直接表达"知识/笔记" */}
            <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round">
              <path d="M7 3.5C5.5 2.5 3.2 2.3 1.5 3.1V11c1.7-.8 4-.6 5.5.4 1.5-1 3.8-1.2 5.5-.4V3.1C10.8 2.3 8.5 2.5 7 3.5z" />
              <path d="M7 3.5V11.4" />
            </svg>
          </button>
          <button
            className="p-1.5 text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50 flex-shrink-0"
            title="添加服务"
            onClick={onCreateService}
          >
            <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.5">
              <line x1="7" y1="2" x2="7" y2="12"/><line x1="2" y1="7" x2="12" y2="7"/>
            </svg>
          </button>
          <button
            className="p-1.5 text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50 flex-shrink-0"
            title="收起服务列表"
            onClick={onToggle}
          >
            <PanelToggleIcon />
          </button>
        </div>
      </div>

      {/* 服务列表（dnd-kit 拖拽排序：拖手柄排序，整卡点击编辑） */}
      <div className="flex-1 overflow-auto py-1">
        {services.length === 0 && (
          servicesLoading ? (
            // 列表空 ≠ 没有服务：缓存未命中（首次进入该项目）时列表本来就是空的，
            // 直接显示「暂无服务」是在说一件没根据的话（UX-18）
            <div className="flex flex-col items-center justify-center py-16 px-4 text-center gap-2">
              <span className="w-[16px] h-[16px] border-2 border-nexus-accent/30 border-t-nexus-accent rounded-full animate-spin" />
              <span className="text-[12px] text-nexus-muted">加载中…</span>
            </div>
          ) : (
            <div className="flex flex-col items-center justify-center py-16 px-4 text-center">
              <span className="text-[24px] opacity-[0.08] select-none font-extralight mb-2">S</span>
              <span className="text-[12px] text-nexus-muted mb-3">暂无服务</span>
              <button
                className="px-4 py-1.5 text-[12px] bg-nexus-accent text-white rounded-md hover:bg-nexus-accent-hover"
                onClick={onCreateService}
              >添加服务</button>
            </div>
          )
        )}
        <DndContext sensors={sensors} onDragEnd={handleDragEnd}>
          <SortableContext items={services.map(s => s.id)} strategy={verticalListSortingStrategy}>
            {services.map(svc => (
              <ServiceTreeEntry
                key={svc.id}
                service={svc}
                running={isServiceRunning(svc)}
                failed={failedInfoOf(svc) !== null}
                failure={failedInfoOf(svc)}
                runningInfo={runningInfoOf(svc)}
                followedLog={followedLogOf(svc)}
                isEditing={editingService?.id === svc.id}
                onEdit={() => onEditService(svc)}
                onRefresh={load}
                onContextMenu={(id, name) => setDeleteSvcTarget({ id, name })}
                onViewLog={() => handleViewLog(svc)}
                onRunToolCommand={handleRunToolCommand}
              />
            ))}
          </SortableContext>
        </DndContext>
      </div>

      {/* 底部操作 */}
      <div className="flex items-center gap-2 px-4 py-2.5 border-t border-nexus-border flex-shrink-0">
        <button
          className="flex-1 px-3 py-1.5 text-[12px] bg-nexus-success/15 text-nexus-success rounded-md hover:bg-nexus-success/25 disabled:opacity-40 font-medium"
          // 详情未落地时也必须禁用：此时动作取不到 `detail.project.id`，点了是**空操作**——
          // 按钮看着能点却没反应，比禁用更让人困惑
          disabled={loading.__startAll__ || loading.__stopAll__ || servicesLoading || services.length === 0}
          onClick={handleStartAll}
        >{loading.__startAll__ ? '启动中…' : '▶ 全部启动'}</button>
        {/* 停止有独立的忙碌态：启动在等就绪（可能数分钟）期间必须保持可点——
            点击会取消本轮批量启动，不再拉起后面排队的服务；只有停止自身进行中才禁用 */}
        <button
          className="flex-1 px-3 py-1.5 text-[12px] bg-nexus-error/15 text-nexus-error rounded-md hover:bg-nexus-error/25 disabled:opacity-40 font-medium"
          disabled={loading.__stopAll__ || servicesLoading || services.length === 0}
          onClick={handleStopAll}
          title="停止全部（正在进行的批量启动也会一起取消）"
        >{loading.__stopAll__ ? '停止中…' : '■ 全部停止'}</button>
      </div>
    </div>
  );
}

// ── 服务模板库区块（右侧面板下半区） ───────────────────────

interface TemplateSectionProps {
  templates: ServiceTemplate[];
  busy: boolean;
  /** 正在编辑的模板 ID（用于卡片高亮） */
  editingId: string | null;
  /** 点击模板卡片：打开模板编辑面板 */
  onEdit: (tpl: ServiceTemplate) => void;
  onAdd: (tpl: ServiceTemplate) => void;
  /** 请求删除（父组件弹确认框） */
  onRequestDelete: (tpl: ServiceTemplate) => void;
  /** 模板卡片拖拽排序持久化 */
  onReorderTemplates: (orderedIds: string[]) => void;
  /** 新建空白模板（打开编辑面板，保存时由编辑面板走 create） */
  onCreate: () => void;
  /** 从 JSON 文件导入（重名自动改名） */
  onImport: () => void;
  /** 导出全部模板 */
  onExportAll: () => void;
  /** 导出单个模板（右键菜单） */
  onExportOne: (tpl: ServiceTemplate) => void;
}

function TemplateSection({ templates, busy, editingId, onEdit, onAdd, onRequestDelete, onReorderTemplates, onCreate, onImport, onExportAll, onExportOne }: TemplateSectionProps) {
  // dnd-kit 拖拽排序：长按 250ms 激活（delay 期间移动超过 5px 则取消，视为普通点击），
  // 快速点击照常打开编辑面板
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { delay: 250, tolerance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );
  const handleDragEnd = useCallback((event: DragEndEvent) => {
    const { active, over } = event;
    if (!over || active.id === over.id) return;
    const oldIndex = templates.findIndex(t => t.id === active.id);
    const newIndex = templates.findIndex(t => t.id === over.id);
    if (oldIndex === -1 || newIndex === -1) return;
    onReorderTemplates(arrayMove(templates, oldIndex, newIndex).map(t => t.id));
  }, [templates, onReorderTemplates]);
  /** 「更多」菜单的坐标（null = 关闭）。导入/导出放菜单里用文字说清，避免猜图标 */
  const [moreMenu, setMoreMenu] = useState<{ x: number; y: number } | null>(null);
  return (
    <div className="flex flex-col h-full">
      {/* 头部 */}
      <div className="flex items-center gap-2 px-4 h-[42px] border-b border-nexus-border flex-shrink-0">
        <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3" className="text-nexus-muted flex-shrink-0">
          <path d="M7 1.5l1.4 2.9 3.1.4-2.3 2.2.6 3.1L7 8.8l-2.8 1.3.6-3.1L2.5 4.8l3.1-.4L7 1.5z"/>
        </svg>
        <span className="text-[13px] text-nexus-text font-medium truncate min-w-0">服务模板库</span>
        {/* 新建留在标题栏；导入/导出是低频库级操作，收进「⋯」菜单用文字说清
            （单个模板的导出在它自己的右键菜单里）。

            加号尺寸与「项目服务」的「+」严格对齐（p-1.5 / rounded-md / 14px 图标 / 描边 1.5）：
            两块面板上下相邻，图标差 1px、内边距差 0.5 都看得出来 */}
        <div className="ml-auto flex items-center gap-1 flex-shrink-0">
          <button
            className="p-1.5 text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50 flex-shrink-0 transition-colors disabled:opacity-30 disabled:hover:bg-transparent"
            title="新建模板"
            onClick={onCreate}
          >
            <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.5">
              <line x1="7" y1="2" x2="7" y2="12" /><line x1="2" y1="7" x2="12" y2="7" />
            </svg>
          </button>
          {/* 导入/导出是低频库级操作：收进「更多」菜单，用文字而不是图标说清。
              直接画箭头图标容易被猜成“下载/上传”，配中文标签又会让窄标题栏变挤 */}
          <button
            className="p-1.5 text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50 flex-shrink-0 transition-colors"
            title="更多模板操作"
            aria-label="更多模板操作"
            aria-haspopup="menu"
            onMouseDown={e => e.stopPropagation()}
            onClick={(e) => {
              if (moreMenu) {
                setMoreMenu(null);
                return;
              }
              const rect = e.currentTarget.getBoundingClientRect();
              setMoreMenu({ x: Math.max(8, rect.right - 180), y: rect.bottom + 4 });
            }}
          >
            <svg width="14" height="14" viewBox="0 0 14 14" fill="currentColor">
              <circle cx="3" cy="7" r="1" /><circle cx="7" cy="7" r="1" /><circle cx="11" cy="7" r="1" />
            </svg>
          </button>
          {moreMenu && createPortal(
            <ContextMenu x={moreMenu.x} y={moreMenu.y} onClose={() => setMoreMenu(null)}>
              <div className="py-1">
                <ContextMenuItem
                  icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round">
                    {/* 原导入图标（下箭头），按要求与导入项交换 */}
                    <path d="M5 1.5v4" /><polyline points="3,3.8 5,5.8 7,3.8" /><path d="M1.5 8.5h7" />
                  </svg>}
                  label="导出全部模板"
                  disabled={templates.length === 0}
                  onClick={() => { setMoreMenu(null); onExportAll(); }}
                />
                <ContextMenuItem
                  icon={<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" strokeLinejoin="round">
                    {/* 原导出图标（上箭头），按要求与导出项交换 */}
                    <path d="M5 5.5v-4" /><polyline points="3,3.2 5,1.2 7,3.2" /><path d="M1.5 8.5h7" />
                  </svg>}
                  label="从文件导入模板"
                  onClick={() => { setMoreMenu(null); onImport(); }}
                />
              </div>
            </ContextMenu>,
            document.body,
          )}
        </div>
      </div>

      {/* 模板列表（dnd-kit 拖拽排序：拖手柄排序，整卡点击编辑） */}
      <div className="flex-1 overflow-auto py-1">
        {templates.length === 0 ? (
          <div className="flex flex-col items-center justify-center py-10 px-4 text-center">
            <span className="text-[24px] opacity-[0.08] select-none font-extralight mb-2">T</span>
            <span className="text-[12px] text-nexus-muted mb-1">暂无模板</span>
            <span className="text-[11px] text-nexus-muted/60">点标题栏的「+」新建，或编辑服务时点「另存为模板」</span>
          </div>
        ) : (
          <DndContext sensors={sensors} onDragEnd={handleDragEnd}>
            <SortableContext items={templates.map(t => t.id)} strategy={verticalListSortingStrategy}>
              {templates.map(tpl => (
                <TemplateTreeEntry
                  key={tpl.id}
                  tpl={tpl}
                  busy={busy}
                  isEditing={tpl.id === editingId}
                  onEdit={onEdit}
                  onAdd={onAdd}
                  onRequestDelete={onRequestDelete}
                  onExport={onExportOne}
                />
              ))}
            </SortableContext>
          </DndContext>
        )}
      </div>
    </div>
  );
}
