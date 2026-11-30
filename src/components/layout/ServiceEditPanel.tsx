import { Fragment, useEffect, useId, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { arrayMove } from '@dnd-kit/sortable';
import {
  serviceApi, parseToolCommands,
  type BootCredentialMode, type Service, type ToolCommand,
} from '../../services/service';
import { pickDirectory } from '../../services/system';
import { useToolStore } from '../../stores/toolStore';
import { readServiceDraft, serviceDraftKey, useServiceDraftStore } from '../../stores/serviceDraftStore';
import { ToolsManagerModal } from './ToolsManagerModal';
import { showNotification } from '../ui/Toast';
import { reportError } from '../../utils/error';
import { baseName } from '../../utils/path';
import { watchPathsAfterCwdChange } from '../../utils/watchPaths';
import { useClickOutside } from '../../hooks/useClickOutside';
import {
  BOOT_CHECK_KIND_LABEL, parseBootCheck, serializeBootCheck,
  type BootCheckKind,
} from '../../utils/bootCheck';

const WATCH_MODE_OFF = 0;
const WATCH_MODE_CONFIRM = 1;
const WATCH_MODE_AUTO = 2;
/** 仅 AI 修改后重启：不挂文件监听，由 MCP 的 restart_services_after_edit 显式触发 */
const WATCH_MODE_AI = 3;

/**
 * 崩溃自动重启的规则说明。
 *
 * 只放在开关行的悬浮提示里：这段文字是"看一次就够"的说明，常驻会占三行纵向空间，
 * 而这个面板本来就长。`\n` 让 Windows/Chromium 的原生 tooltip 分行显示。
 */
const CRASH_RESTART_HINT =
  '运行满 10 秒后意外退出才重启；启动失败（如代码改到一半）不会重启，避免反复拉起。\n'
  + '10 分钟内最多 5 次，退避 2/5/15/30/60 秒。\n'
  + '对本地启动和开机启动的服务都生效。';

/** 模板模式多一句：这个开关在模板里只是"预制值"，真正生效是在从模板添加服务之后 */
const CRASH_RESTART_HINT_TEMPLATE =
  CRASH_RESTART_HINT + '\n模板：从模板添加服务时复制给新服务。';

/** 配置面板输入框统一样式（配置表单与工具命令表单各有一份，逐字相同——改一处漏一处会出现两种输入框） */
const INPUT_CLS = "w-full mt-1 px-2.5 py-1.5 text-[13px] bg-nexus-bg border border-nexus-border rounded-md text-nexus-text placeholder:text-nexus-muted/50 focus:outline-none focus:border-nexus-accent transition-colors";

/**
 * 可纵向拖拽的 textarea（启动命令 / 重启前构建命令 / 工具命令共用）。
 *
 * 为什么不用原生 `resize-y`：Chromium 的拖拽角画在输入框右下角，而内容溢出时
 * 竖向滚动条也在右侧——两个控件叠在同一个角上，看起来像坏了（实测用户反馈）。
 * 这里把拖拽条移到输入框下方：滚动条留在框内右侧，拖拽条独立，互不遮挡。
 * 高度只影响本次面板展示，不落库；重新打开面板回到 rows=2 的初始高度。
 */
function ResizableTextarea({
  id, value, onChange, placeholder,
}: {
  id: string;
  value: string;
  onChange: (e: React.ChangeEvent<HTMLTextAreaElement>) => void;
  placeholder?: string;
}) {
  const ref = useRef<HTMLTextAreaElement>(null);
  const [height, setHeight] = useState<number | null>(null);

  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    const el = ref.current;
    if (!el) return;
    e.preventDefault();
    const startY = e.clientY;
    const startHeight = el.offsetHeight;
    const minHeight = 40;
    const maxHeight = Math.max(minHeight, Math.floor(window.innerHeight * 0.6));
    const onMove = (ev: PointerEvent) => {
      setHeight(Math.min(maxHeight, Math.max(minHeight, startHeight + ev.clientY - startY)));
    };
    const onUp = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
      document.body.style.cursor = '';
      document.body.style.userSelect = '';
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);
    document.body.style.cursor = 'ns-resize';
    document.body.style.userSelect = 'none';
  };

  return (
    <>
      <textarea
        ref={ref}
        id={id}
        rows={2}
        value={value}
        onChange={onChange}
        placeholder={placeholder}
        style={height == null ? undefined : { height }}
        className={`${INPUT_CLS} font-mono resize-none`}
      />
      <div
        role="separator"
        aria-orientation="horizontal"
        aria-label="上下拖拽调整输入框高度"
        title="上下拖拽调整高度"
        onPointerDown={onPointerDown}
        className="group mt-0.5 flex h-2 cursor-ns-resize items-center justify-center"
      >
        <span className="h-0.5 w-9 rounded-full bg-nexus-border group-hover:bg-nexus-muted/60" />
      </div>
    </>
  );
}

/** 就绪检查分段控件的短标签（完整名称见 BOOT_CHECK_KIND_LABEL，作为 title 提示） */
const BOOT_CHECK_KIND_SHORT: Record<BootCheckKind, string> = {
  none: '进程存活',
  delay: '固定等待',
  tcp: 'TCP 端口',
  logContains: '日志关键字',
};

/**
 * 遮蔽环境变量文本里的**值**（保留键名与行结构，用户仍能看出配了哪些变量）。
 *
 * 只用于**显示**：面板内部状态与保存路径始终是真实值（遮蔽态 textarea 只读，
 * 不存在"把掩码存进配置"的可能）。`KEY=`（空值）、注释行、无 `=` 的行原样保留。
 */
function maskEnvValues(text: string): string {
  return text
    .split('\n')
    .map(line => {
      const eq = line.indexOf('=');
      if (eq < 0) return line;
      const key = line.slice(0, eq);
      const value = line.slice(eq + 1);
      if (value.trim() === '') return line;
      // 固定长度掩码：不泄露原值长度（长度本身也能透露信息）
      return `${key}=••••••`;
    })
    .join('\n');
}

/**
 * 编辑对象：服务或模板（模板无 project_id/sort_index，其余字段一致；模板额外带 open_tool_id）。
 *
 * `project_id` 是**可选**的：编辑既有对象时后端不需要它，而"新建服务"要靠它确定归属
 * （见 handleSave 的 add 分支）——服务对象本来就带着它，模板没有。
 */
type ServiceConfig = Omit<
  Service,
  'project_id' | 'sort_index' | 'boot_enabled' | 'boot_order' | 'boot_check' | 'boot_required' | 'boot_credential_mode'
> & {
  open_tool_id?: string;
  project_id?: string;
  /** 模板对象没有开机字段（模板不携带开机语义）——服务对象上一定有 */
  boot_enabled?: boolean;
  boot_order?: number;
  boot_check?: string;
  boot_required?: boolean;
  boot_credential_mode?: BootCredentialMode;
};

interface Props {
  service: ServiceConfig;
  onSave: () => void;
  /** 编辑模式：template 时保存到模板库，并隐藏「另存为模板」 */
  mode?: 'service' | 'template';
  /** 面板标题（有值时显示标题栏，区分服务/模板编辑） */
  title?: string;
  /** 关闭面板（标题栏右端的 ✕）。不传则不渲染 ✕——旧调用点仍可靠"再点一次卡片"关闭 */
  onClose?: () => void;
  /** 另存为模板成功后的回调（父组件刷新模板库） */
  onSavedAsTemplate?: () => void;
  /**
   * 所属项目的根目录：工作目录为空时，「选择工作目录」从这里开始浏览。
   *
   * 为什么需要它：新建服务的工作目录是空串，直接弹选择器会落在系统的上次位置
   * （可能是文档目录），而服务绝大多数就放在项目里——从项目根开始更省一次远距离导航。
   * 模板不传（模板是跨项目复用的，没有"所属项目"）。
   */
  projectPath?: string;
  /** 面板右侧偏移（px）= 服务列宽度：服务列 absolute 覆盖在主区域上，编辑面板需显示在其左侧 */
  rightOffset?: number;
}

export function ServiceEditPanel({ service, onSave, mode = 'service', title, projectPath, rightOffset = 360, onSavedAsTemplate, onClose }: Props) {
  /** 草稿键与面板的编辑目标一一对应（见 serviceDraftStore 的六条丢失路径说明） */
  const draftKey = serviceDraftKey(service.id, mode);
  /**
   * 挂载时读一次草稿恢复表单；不订阅，避免每次写入草稿导致本组件多渲染一轮。
   *
   * **新建时不恢复**（`service.id` 为空）：新建的草稿键是固定的空串，一恢复就会把
   * 上一次没保存的内容带进来——而用户点「新建」期望的是空表单（用户反馈过
   * "新增功能要做好清空操作"）。编辑既有对象时草稿照常生效，那是它本来的用途。
   */
  const [initialDraft] = useState(() => (service.id ? readServiceDraft(draftKey) : undefined));
  const [name, setName] = useState(initialDraft?.name ?? service.name);
  const [command, setCommand] = useState(initialDraft?.command ?? service.command);
  const [cwd, setCwd] = useState(initialDraft?.cwd ?? service.cwd);
  const [watchPaths, setWatchPaths] = useState(initialDraft?.watchPaths ?? service.watch_paths);
  /**
   * 用户是否在本面板里**手动编辑过**监听路径（不是 ref 触发渲染，只是状态标记）。
   *
   * 工作目录一变就把监听路径重置为跟随新目录（见 utils/watchPaths 的说明：模板带过来的
   * 路径多半指向模板作者的机器）。但用户亲手改过的监听路径是明确意图（多根监听等），
   * 不能被一次目录改动静默覆盖——这个标记就是两者的分界。
   */
  const watchPathsTouchedRef = useRef(false);
  const [watchInclude, setWatchInclude] = useState(initialDraft?.watchInclude ?? service.watch_include);
  const [watchExclude, setWatchExclude] = useState(initialDraft?.watchExclude ?? service.watch_exclude);
  const [envVars, setEnvVars] = useState(initialDraft?.envVars ?? service.env_vars);
  /** 环境变量值是否明文显示（默认遮蔽，见 maskEnvValues） */
  const [showEnvValues, setShowEnvValues] = useState(false);
  const [restartMode, setRestartMode] = useState(initialDraft?.restartMode ?? service.restart_mode);
  /** 变更后重启是低频设置：默认折叠成一行，标题行显示当前模式与是否配置构建 */
  const [restartExpanded, setRestartExpanded] = useState(false);
  /** 行为 / 打开方式 / 工具命令同样是低频设置：默认折叠，标题行给摘要 */
  const [behaviorExpanded, setBehaviorExpanded] = useState(false);
  const [openToolExpanded, setOpenToolExpanded] = useState(false);
  const [toolCommandsExpanded, setToolCommandsExpanded] = useState(false);
  /** 重启前构建命令（空 = 不构建；只在重启路径执行） */
  const [buildCommand, setBuildCommand] = useState(
    initialDraft?.buildCommand ?? service.build_command ?? '',
  );
  /** 构建超时（秒）：0 = 不限制；缺省 600 */
  const [buildTimeout, setBuildTimeout] = useState(
    String(initialDraft?.buildTimeoutSecs ?? service.build_timeout_secs ?? 600),
  );
  const buildTimeoutNum = buildTimeout.trim() === '' ? 600 : Number(buildTimeout);
  /** 折叠态标题行的模式摘要（与四段式选择器同一套值） */
  const restartModeLabel = restartMode === WATCH_MODE_AI ? 'AI 修改后'
    : restartMode === WATCH_MODE_AUTO ? '自动重启'
    : restartMode === WATCH_MODE_CONFIRM ? '确认重启'
    : '关闭';
  const [enabled, setEnabled] = useState(initialDraft?.enabled ?? service.enabled);
  const [showFileTree, setShowFileTree] = useState(initialDraft?.showFileTree ?? service.show_file_tree);
  /** 崩溃后自动重启（服务级；本地启动与开机启动共用。默认开） */
  const [crashRestart, setCrashRestart] = useState(
    initialDraft?.crashRestart ?? service.crash_restart ?? true,
  );
  /** 模板与服务共用同一个开关；模板模式的提示多一句"从模板添加服务时复制" */
  const crashRestartHint = mode === 'template' ? CRASH_RESTART_HINT_TEMPLATE : CRASH_RESTART_HINT;
  /** 卡片「打开」按钮：默认关；端口 0 = 自动（唯一监听端口时直接用它） */
  const [openEnabled, setOpenEnabled] = useState(initialDraft?.openEnabled ?? service.open_enabled ?? false);
  const [openPort, setOpenPort] = useState(String(initialDraft?.openPort ?? service.open_port ?? 0));
  const openPortNum = openPort.trim() === '' ? 0 : Number(openPort);

  // 开机启动：模板不携带这组字段，service 上可能没有（模板编辑时统统按关闭处理）
  const [originalBoot] = useState(() => parseBootCheck(service.boot_check));
  const [bootEnabled, setBootEnabled] = useState(initialDraft?.bootEnabled ?? service.boot_enabled ?? false);
  const [bootOrder, setBootOrder] = useState(initialDraft?.bootOrder ?? service.boot_order ?? 0);
  const [bootCheckKind, setBootCheckKind] = useState<BootCheckKind>(
    initialDraft?.bootCheckKind ?? originalBoot.kind,
  );
  const [bootCheckValue, setBootCheckValue] = useState(
    initialDraft?.bootCheckValue ?? originalBoot.value,
  );
  const [bootRequired, setBootRequired] = useState(initialDraft?.bootRequired ?? service.boot_required ?? false);
  const [bootCredentialMode, setBootCredentialMode] = useState<BootCredentialMode>(
    initialDraft?.bootCredentialMode ?? service.boot_credential_mode ?? 's4u',
  );

  // 本地服务的就绪检查（模板不携带）。形状与开机检查相同，复用同一套表单转换。
  const [originalHealth] = useState(() => parseBootCheck(service.health_check ?? ''));
  const [healthCheckKind, setHealthCheckKind] = useState<BootCheckKind>(
    initialDraft?.healthCheckKind ?? originalHealth.kind,
  );
  const [healthCheckValue, setHealthCheckValue] = useState(
    initialDraft?.healthCheckValue ?? originalHealth.value,
  );
  /** 就绪检查是低频设置：默认折叠，标题行只显示当前检查方式 */
  const [healthExpanded, setHealthExpanded] = useState(false);

  const [saving, setSaving] = useState(false);
  const [savingTemplate, setSavingTemplate] = useState(false);
  /** 「放弃修改」的两步确认（UX-19）：它同时会清掉草稿，一次点击不够 */
  const [confirmDiscard, setConfirmDiscard] = useState(false);
  const [showAdvanced, setShowAdvanced] = useState(false);
  /** 开机启动是低频设置：默认折叠，标题行只显示开关状态，展开后才显示参数 */
  const [bootExpanded, setBootExpanded] = useState(false);
  /** 表单字段 id 前缀（UX-11）：label 的 htmlFor 要指向真实存在的 id，用 useId 避免多处手写撞车 */
  const uid = useId();

  // 工具命令状态（DB 里的 TEXT 列属不受信数据，用带校验的解析器而不是裸 JSON.parse）。
  // 原值快照只算一次：dirty 判定每键都要比较，不能每次渲染重新 parse
  const [toolCommands, setToolCommands] = useState<ToolCommand[]>(
    () => initialDraft?.toolCommands ?? parseToolCommands(service.tool_commands),
  );
  const [originalToolCommands] = useState(() => JSON.stringify(parseToolCommands(service.tool_commands)));
  const [editingToolCmd, setEditingToolCmd] = useState<ToolCommand | null>(null);
  const [showToolCmdForm, setShowToolCmdForm] = useState(false);
  const [showToolManager, setShowToolManager] = useState(false);

  // 打开工具绑定（全局工具库 + 当前服务绑定）
  const openTools = useToolStore(s => s.openTools);
  const boundToolId = useToolStore(s => service.id ? s.bindings[service.id] : undefined);
  const bindTool = useToolStore(s => s.bind);
  // 模板模式：默认打开工具存模板字段（随"保存模板"提交，不是即时绑定）
  const [tplToolId, setTplToolId] = useState(initialDraft?.tplToolId ?? service.open_tool_id ?? '');
  /**
   * 新建服务时选中的打开工具。
   *
   * 此时服务还没有 id，而绑定 API 要真实 id——直接调会报"服务ID不能为空"
   * （用户反馈的正是这条）。所以先记在本地，等保存拿到 id 后再真正绑
   * （见 handleSave 的 add 分支）。`null` = 还没动过这个字段。
   */
  const [pendingToolId, setPendingToolId] = useState<string | null>(null);
  // 当前模式生效的工具选择值（服务=store 即时绑定；新建=本地暂存；模板=表单状态）
  const pickerToolId = mode === 'template'
    ? (tplToolId || undefined)
    : (service.id ? boundToolId : (pendingToolId ?? undefined));
  const pickerTool = openTools.find(t => t.id === pickerToolId);
  const pickerToolName = pickerTool?.name;

  /** 行为卡片折叠时的摘要：只列开启项，全部关闭时给一句明确说明 */
  const behaviorSummary = [
    enabled && '跟随启动',
    showFileTree && '目录树',
    crashRestart && '崩溃重启',
    openEnabled && '浏览器打开',
  ].filter(Boolean).join(' · ') || '全部关闭';

  /**
   * 表单是否有未保存修改：与**已持久化的配置**逐字段比较（工具命令按序列化文本比）。
   * 只有 true 时才写草稿——改回原样会自动清掉草稿与未保存标记。
   */
  const formDirty =
    name !== service.name || command !== service.command || cwd !== service.cwd
    || watchPaths !== service.watch_paths || watchInclude !== service.watch_include
    || watchExclude !== service.watch_exclude || envVars !== service.env_vars
    || restartMode !== service.restart_mode || enabled !== service.enabled
    || buildCommand !== (service.build_command ?? '')
    || buildTimeoutNum !== (service.build_timeout_secs ?? 600)
    || showFileTree !== service.show_file_tree
    || crashRestart !== (service.crash_restart ?? true)
    || openEnabled !== (service.open_enabled ?? false)
    || openPortNum !== (service.open_port ?? 0)
    || bootEnabled !== (service.boot_enabled ?? false)
    || bootOrder !== (service.boot_order ?? 0)
    || bootRequired !== (service.boot_required ?? false)
    || bootCredentialMode !== (service.boot_credential_mode ?? 's4u')
    || bootCheckKind !== originalBoot.kind
    || bootCheckValue !== originalBoot.value
    || (mode === 'service' && (healthCheckKind !== originalHealth.kind || healthCheckValue !== originalHealth.value))
    || (mode === 'template' && tplToolId !== (service.open_tool_id ?? ''))
    || JSON.stringify(toolCommands) !== originalToolCommands;

  // 草稿落地：任何字段变化都同步进 store（面板被卸载/切项目也不丢）。
  // 显式列出全部字段而不是空依赖：空依赖会因闭包过期而漏写最新值
  useEffect(() => {
    useServiceDraftStore.getState().setDraft(draftKey, formDirty ? {
      name, command, cwd, watchPaths, watchInclude, watchExclude, envVars,
      restartMode, enabled, showFileTree, crashRestart, openEnabled, openPort: openPortNum,
      toolCommands, buildCommand, buildTimeoutSecs: buildTimeoutNum, tplToolId,
      bootEnabled, bootOrder, bootCheckKind, bootCheckValue, bootRequired, bootCredentialMode,
      healthCheckKind, healthCheckValue,
    } : null);
  }, [draftKey, formDirty, name, command, cwd, watchPaths, watchInclude, watchExclude, envVars,
      restartMode, enabled, showFileTree, crashRestart, openEnabled, openPortNum, toolCommands,
      buildCommand, buildTimeoutNum, tplToolId,
      bootEnabled, bootOrder, bootCheckKind, bootCheckValue, bootRequired, bootCredentialMode,
      healthCheckKind, healthCheckValue]);

  /** 放弃未保存修改：回到已持久化的配置，并清掉草稿 */
  const handleDiscard = () => {
    // 表单已回到持久化值 = 重新回到"用户没碰过监听路径"的状态
    watchPathsTouchedRef.current = false;
    setName(service.name);
    setCommand(service.command);
    setCwd(service.cwd);
    setWatchPaths(service.watch_paths);
    setWatchInclude(service.watch_include);
    setWatchExclude(service.watch_exclude);
    setEnvVars(service.env_vars);
    setRestartMode(service.restart_mode);
    setBuildCommand(service.build_command ?? '');
    setBuildTimeout(String(service.build_timeout_secs ?? 600));
    setEnabled(service.enabled);
    setShowFileTree(service.show_file_tree);
    setCrashRestart(service.crash_restart ?? true);
    setOpenEnabled(service.open_enabled ?? false);
    setOpenPort(String(service.open_port ?? 0));
    setBootEnabled(service.boot_enabled ?? false);
    setBootOrder(service.boot_order ?? 0);
    setBootCheckKind(originalBoot.kind);
    setBootCheckValue(originalBoot.value);
    setBootRequired(service.boot_required ?? false);
    setBootCredentialMode(service.boot_credential_mode ?? 's4u');
    setHealthCheckKind(originalHealth.kind);
    setHealthCheckValue(originalHealth.value);
    setTplToolId(service.open_tool_id ?? '');
    setToolCommands(parseToolCommands(service.tool_commands));
    useServiceDraftStore.getState().setDraft(draftKey, null);
  };

  // 打开方式选择器：自定义浮层（fixed + portal，参考右键菜单模式）。
  // 原生 <select> 的选项样式/展开体验与面板风格割裂，且不可控
  const [toolPickerOpen, setToolPickerOpen] = useState(false);
  const pickerAnchorRef = useRef<HTMLButtonElement | null>(null);
  const [pickerPos, setPickerPos] = useState<{ left: number; top: number; width: number } | null>(null);

  const toolPickerRef = useRef<HTMLDivElement | null>(null);

  // 外部点击 / 滚动 / Escape 时关闭。触发器（anchor）也算"内部"：点在触发器上由它自己的
  // click 显式 toggle，否则会出现"mousedown 刚关掉、click 又打开"导致菜单关不掉。
  // captureScroll：面板的滚动容器非 window，scroll 不冒泡，需捕获阶段监听
  useClickOutside(toolPickerRef, () => setToolPickerOpen(false), {
    refs: [pickerAnchorRef],
    escape: true,
    captureScroll: true,
  });

  const openToolPicker = () => {
    const anchor = pickerAnchorRef.current;
    if (!anchor) return;
    const rect = anchor.getBoundingClientRect();
    // 菜单与触发器等宽（视觉对齐），超出视口时收拢
    const left = Math.max(8, Math.min(rect.left, window.innerWidth - rect.width - 8));
    setPickerPos({ left, top: rect.bottom + 4, width: rect.width });
    setToolPickerOpen(true);
  };

  const handleBindTool = async (toolId: string | null) => {
    setToolPickerOpen(false);
    if (mode === 'template') {
      // 模板：默认打开工具随「保存模板」提交，此处仅改本地状态
      setTplToolId(toolId ?? '');
      return;
    }
    if (!service.id) {
      // 新建中：还没有 id，绑定 API 会报"服务ID不能为空"。先记本地，保存后补绑
      setPendingToolId(toolId);
      return;
    }
    try {
      await bindTool(service.id, toolId);
      showNotification({ variant: 'success', title: toolId ? '已绑定打开工具' : '已解除绑定' });
    } catch (err) {
      reportError('设置打开工具失败', err);
    }
  };

  /**
   * 更新工作目录，并默认把监听路径重置为跟随新目录。
   *
   * 为什么是"默认重置"而不是"只在原本等于旧目录时才跟随"：从模板添加的服务会带着
   * 模板里的 watch_paths（模板作者机器上的绝对路径，或相对旧目录的写法），旧判据
   * （空 / [] / 恰好 [旧 cwd]）识别不出这种情况——用户改完 cwd 很容易忘了改监听路径，
   * 服务于是盯着一个无关位置，"改代码不重启"且界面上看不出任何异常。
   */
  const applyCwd = (next: string) => {
    setCwd(next);
    // 名称跟随工作目录最后一段（与项目表单同一口径）：服务名默认就是目录名，
    // 路径一变先给一个对的默认值；用户随后手改的名称保留到下一次路径变化。
    // 没有实际变化（重新选中同一目录）不动名称。模板不参与：模板名是跨项目复用的标识。
    if (mode === 'service' && next !== cwd) setName(baseName(next));
    const nextWatch = watchPathsAfterCwdChange({ touched: watchPathsTouchedRef.current, nextCwd: next });
    if (nextWatch !== null) setWatchPaths(nextWatch);
  };

  const handleSelectCwd = async () => {
    // 走后端原生选择器：选中的目录会被记为"用户已确认"，项目外目录才允许配置。
    // 初始位置：已填的工作目录 → 所属项目根 → 对话框自己的上次位置；
    // 填的目录尚不存在时后端会从最近一级已存在的上级开始（commands/app.rs::picker_initial_dir）
    const selected = await pickDirectory({
      purpose: 'serviceCwd',
      defaultPath: cwd.trim() || projectPath,
    });
    if (selected) applyCwd(selected);
  };

  const handleSave = async () => {
    setSaving(true);
    try {
      // 模板不携带开机字段：只在服务模式校验/提交
      const boot = serializeBootCheck(bootCheckKind, bootCheckValue);
      if (mode === 'service' && bootEnabled && !boot.ok) {
        reportError('开机启动配置有误', new Error(boot.error));
        setSaving(false);
        return;
      }
      const health = serializeBootCheck(healthCheckKind, healthCheckValue);
      if (mode === 'service' && !health.ok) {
        reportError('就绪检查配置有误', new Error(health.error));
        setSaving(false);
        return;
      }
      if (!Number.isInteger(openPortNum) || openPortNum < 0 || openPortNum > 65535) {
        reportError('打开端口无效', new Error('端口必须在 0-65535 之间（0 = 自动）'));
        setSaving(false);
        return;
      }
      if (!Number.isInteger(buildTimeoutNum) || buildTimeoutNum < 0) {
        reportError('构建超时无效', new Error('构建超时必须是非负整数（秒，0 = 不限制）'));
        setSaving(false);
        return;
      }
      const basePayload = {
        id: service.id, name: name.trim() || service.name,
        command, cwd, watchPaths, watchInclude, watchExclude, envVars, restartMode, enabled,
        showFileTree, openEnabled, openPort: openPortNum,
        toolCommands: JSON.stringify(toolCommands),
        buildCommand: buildCommand.trim(), buildTimeoutSecs: buildTimeoutNum,
      };
      if (mode === 'template') {
        // 模板：默认打开工具随保存提交（从模板添加服务时复制为绑定）
        if (service.id) {
          await serviceApi.updateTemplate({ ...basePayload, openToolId: tplToolId, crashRestart });
        } else {
          // id 为空 = 模板库里刚点「新建」出来的空壳，走 create（id 由后端生成）
          await serviceApi.createServiceTemplate({
            name: name.trim(), command, cwd, watchPaths, watchInclude, watchExclude,
            envVars, restartMode, enabled, showFileTree, openEnabled, openPort: openPortNum,
            toolCommands: JSON.stringify(toolCommands),
            buildCommand: buildCommand.trim(), buildTimeoutSecs: buildTimeoutNum,
            openToolId: tplToolId, crashRestart,
          });
        }
      } else if (!service.id) {
        // 新建服务：项目里还没有这条记录，走 add。**带全字段**——这正是把"添加服务"
        // 从弹窗换成面板的理由：那里只能填三个字段，其余四项由后端写死，用户得建完
        // 再开一次面板补
        const created = await serviceApi.add({
          projectId: service.project_id ?? '',
          name: name.trim(), command, cwd, watchPaths,
          // 空值 = "还没配" → 不传，由后端填默认。那套默认排除目录的**唯一来源在后端**，
          // 前端再抄一份迟早与它漂移（现在前端的 placeholder 只有 4 行，后端有 8 行，
          // 已经不一致了——正好说明不该抄）
          watchInclude: watchInclude || undefined,
          watchExclude: watchExclude || undefined,
          envVars, restartMode, enabled, showFileTree, openEnabled, openPort: openPortNum,
          toolCommands: JSON.stringify(toolCommands),
          buildCommand: buildCommand.trim(), buildTimeoutSecs: buildTimeoutNum,
          bootEnabled, bootOrder, bootCheck: boot.json, bootRequired, bootCredentialMode,
          healthCheck: health.json, crashRestart,
        });
        // 保存拿到 id 之后才能绑：新建时选的打开工具在这里补上
        if (pendingToolId) {
          try {
            await bindTool(created.id, pendingToolId);
          } catch (err) {
            // 服务已经建好了——绑定失败不该让整次保存看起来像失败了
            reportError('服务已创建，但设置打开工具失败', err);
          }
        }
      } else {
        const res = await serviceApi.update({
          ...basePayload,
          bootEnabled, bootOrder, bootCheck: boot.json, bootRequired, bootCredentialMode,
          healthCheck: health.json, crashRestart,
        });
        // 配置已落库，但文件监听没跟上必须说出来（CQ-35）：不说的话界面提示"已保存"，
        // 而用户改文件毫无反应——这正是 file_watcher.rs 把同类结论从 Ok(()) 改成 Err 的原因
        if (!res.watch_refreshed) {
          reportError('配置已保存，但文件监听未生效', res.watch_error, {
            variant: 'warning',
            description: `改文件可能不会触发重启：${res.watch_error}`,
          });
        }
        if (res.boot_manifest_error) {
          reportError('配置已保存，但开机启动清单未同步', res.boot_manifest_error, {
            variant: 'warning',
            description: '下次开机可能仍使用旧的服务清单，请到「设置 > 服务开机启动」检查',
          });
        }
      }
      // 已持久化：草稿使命完成（否则重新打开面板会把旧编辑又"复活"回来）
      useServiceDraftStore.getState().setDraft(draftKey, null);
      onSave();
    } catch (e: unknown) {
      reportError(mode === 'template' ? '保存模板配置失败' : '保存服务配置失败', e);
    }
    setSaving(false);
  };

  // 另存为模板：值拷贝当前已持久化的服务配置到全局模板库（跨项目复用）
  const handleSaveAsTemplate = async () => {
    setSavingTemplate(true);
    try {
      const tpl = await serviceApi.saveServiceAsTemplate(service.id);
      showNotification({ title: `已保存为模板「${tpl.name}」` });
      onSavedAsTemplate?.();
    } catch (e: unknown) {
      reportError('保存模板失败', e);
    }
    setSavingTemplate(false);
  };

  // 添加/更新工具命令
  const handleSaveToolCommand = (cmd: ToolCommand) => {
    setToolCommands(prev => {
      const idx = prev.findIndex(c => c.id === cmd.id);
      if (idx >= 0) {
        const updated = [...prev];
        updated[idx] = cmd;
        return updated;
      }
      return [...prev, cmd];
    });
    setEditingToolCmd(null);
    setShowToolCmdForm(false);
  };

  // 删除工具命令
  const handleDeleteToolCommand = (id: string) => {
    setToolCommands(prev => prev.filter(c => c.id !== id));
  };

  // 编辑工具命令
  const handleEditToolCommand = (cmd: ToolCommand) => {
    setEditingToolCmd(cmd);
    setShowToolCmdForm(true);
  };

  /**
   * 工具命令上移/下移。
   *
   * 顺序就是数组顺序，也正是右键菜单里的排列顺序（菜单按这个数组渲染），
   * 所以这里改完跟着表单一起保存即可——`formDirty` 按序列化文本比较，重排会自动算作"未保存的修改"，
   * 不需要额外的脏标记。
   *
   * 用 dnd-kit 的 `arrayMove`（服务卡片与模板的拖拽排序用的是同一个函数）：自己写 splice
   * 容易在下标越界时静默把元素挪错位，而边界判断只需要在调用点拦一下。
   */
  const moveToolCommand = (id: string, delta: number) => {
    setToolCommands(prev => {
      const idx = prev.findIndex(c => c.id === id);
      const to = idx + delta;
      if (idx < 0 || to < 0 || to >= prev.length) return prev; // 首/尾再移就原地不动
      return arrayMove(prev, idx, to);
    });
  };

  const labelCls = "text-[11px] font-semibold text-nexus-muted uppercase tracking-wider";
  const cardCls = "bg-nexus-bg/30 border border-nexus-border/50 rounded-lg p-3.5";

  return (
    <div className="absolute top-0 bottom-0 w-[360px] bg-nexus-surface border-l border-nexus-border flex flex-col z-[60] shadow-2xl"
      style={{ right: rightOffset }}>
      {/* 标题栏：标题 + 关闭。
          为什么要有 ✕（用户反馈"点开了怎么关"）：此前退出只有"再点一次同一张卡片"
          这条隐蔽路径（toggle），面板上看不出任何出口 */}
      {(title || onClose) && (
        <div className="flex items-center gap-2 px-4 h-[42px] border-b border-nexus-border flex-shrink-0">
          <span className="flex-1 min-w-0 text-[13px] text-nexus-text font-medium truncate">{title}</span>
          {onClose && (
            <button
              type="button"
              className="flex-shrink-0 -mr-1 p-1 text-nexus-muted rounded hover:text-nexus-text hover:bg-nexus-hover/50 transition-colors"
              // 说清楚"关了不会丢"：下面的未保存提示条也写着同一件事
              title="关闭（未保存的改动会留作草稿，下次打开还在）"
              onClick={onClose}
            >
              <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round">
                <line x1="3" y1="3" x2="9" y2="9" />
                <line x1="9" y1="3" x2="3" y2="9" />
              </svg>
            </button>
          )}
        </div>
      )}

      {/* 未保存提示：面板的字段改动会随面板卸载/切项目保留（草稿按 id 存），
          但没有持久化——这里给一个显式出口，避免用户以为已经保存 */}
      {formDirty && (
        /* 放弃修改会**永久清掉草稿**（不只是把表单还原），所以走两步确认（UX-19）。
           确认态**不再保留**"有未保存的修改"那句：360px 的抽屉里，提示 + 问题 +
           两个按钮挤在同一行必然换行、又被 28px 的行高裁掉（实际表现是文字溢出/错位）。
           这一步只需说清后果并给出两个成对的操作，所以换成红底的确认行 + 两个实心按钮。 */
        confirmDiscard ? (
          <div className="flex items-center gap-2 px-4 min-h-[30px] py-1 flex-shrink-0 bg-nexus-error/10 border-b border-nexus-error/30">
            <span className="w-1.5 h-1.5 rounded-full bg-nexus-error flex-shrink-0" />
            {/* 提示语完整换行显示（不截断）：短句被省略后读不到完整后果 */}
            <span
              className="flex-1 min-w-0 text-[11.5px] text-nexus-error"
              title="丢弃这些修改并清掉草稿？此操作不可撤销"
            >丢弃这些修改并清掉草稿？</span>
            <button
              className="flex-shrink-0 h-[22px] px-2 rounded-md text-[11px] text-nexus-text-muted border border-nexus-border hover:text-nexus-text hover:bg-nexus-hover/50 transition-colors"
              onClick={() => setConfirmDiscard(false)}
            >取消</button>
            <button
              className="flex-shrink-0 h-[22px] px-2 rounded-md text-[11px] font-medium text-nexus-error border border-nexus-error/40 bg-nexus-error/15 hover:bg-nexus-error/25 transition-colors"
              onClick={() => { setConfirmDiscard(false); handleDiscard(); }}
            >确认放弃</button>
          </div>
        ) : (
          // min-h + py 而不是固定 h：提示语现在完整换行（不再 truncate），换行时行高要能长
          <div className="flex items-center gap-2 px-4 min-h-[28px] py-1 flex-shrink-0 bg-nexus-warning/10 border-b border-nexus-warning/25">
            <span className="w-1.5 h-1.5 rounded-full bg-nexus-warning flex-shrink-0" />
            <span className="flex-1 min-w-0 text-[11.5px] text-nexus-warning">
              有未保存的修改（切换服务/面板不会丢失）
            </span>
            <button
              className="flex-shrink-0 text-[11.5px] text-nexus-warning hover:underline"
              title="回到已保存的配置（会丢弃本面板里未保存的改动与草稿，不可撤销）"
              onClick={() => setConfirmDiscard(true)}
            >放弃修改</button>
          </div>
        )
      )}
      <div className="flex-1 overflow-auto p-3 space-y-3">
        {/* ── 基本信息卡片 ── */}
        <div className={cardCls}>
          <div className="space-y-3">
            <div>
              <label htmlFor={`${uid}-name`} className={labelCls}>名称</label>
              <input id={`${uid}-name`} className={INPUT_CLS} value={name} onChange={e => setName(e.target.value)} />
            </div>
            <div>
              <label htmlFor={`${uid}-command`} className={labelCls}>启动命令</label>
              {/* 长命令（多参数 / 串联命令）可上下拖拽展开；拖拽条在框下方，避开滚动条 */}
              <ResizableTextarea id={`${uid}-command`} value={command}
                onChange={e => setCommand(e.target.value)} placeholder="npm run dev" />
            </div>
            <div>
              <label htmlFor={`${uid}-cwd`} className={labelCls}>工作目录</label>
              <div className="relative mt-1">
                <input id={`${uid}-cwd`} className={`${INPUT_CLS} pr-8`} value={cwd}
                  // 说清副作用：改目录会重置监听路径（用户手动改过的除外），
                  // 否则用户会以为"只改了目录"
                  title="修改工作目录会把监听路径重置为新的工作目录（在本面板里手动改过监听路径则保留）"
                  onChange={e => applyCwd(e.target.value)} placeholder="/path/to/service" />
                <button
                  aria-label="选择工作目录"
                  className="absolute right-1.5 top-1/2 -translate-y-1/2 p-1 text-nexus-muted hover:text-nexus-text rounded"
                  onClick={handleSelectCwd}
                >
                  <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3"><rect x="1" y="3" width="12" height="9" rx="1"/><path d="M1 5h12"/><path d="M5 1h2l1 2H5z"/></svg>
                </button>
              </div>
            </div>
          </div>
        </div>

        {/* ── 行为设置卡片 ── */}
        <div className={cardCls}>
          <button
            type="button"
            className="flex items-center gap-1.5 w-full text-left"
            aria-expanded={behaviorExpanded}
            onClick={() => setBehaviorExpanded(v => !v)}
          >
            <svg
              className={`flex-shrink-0 text-nexus-muted transition-transform ${behaviorExpanded ? 'rotate-90' : ''}`}
              width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round"
            >
              <polyline points="3,1 7,5 3,9" />
            </svg>
            <span className="flex-1 min-w-0 text-[13px] text-nexus-text truncate">行为</span>
            <span
              className="flex-shrink-0 max-w-[150px] truncate text-[10px] leading-[16px] px-1.5 rounded-full bg-nexus-hover/40 text-nexus-muted"
              title={behaviorSummary}
            >
              {behaviorSummary}
            </span>
          </button>

          {behaviorExpanded && (
            <div className="mt-3 pt-3 border-t border-nexus-border/30">
          <div className="space-y-1">
            {[
              { checked: enabled, onChange: setEnabled, label: '跟随项目启动' },
              { checked: showFileTree, onChange: setShowFileTree, label: '在项目列表中显示目录树' },
            ].map((item, i) => (
              <div
                key={i}
                className="flex items-center gap-2.5 px-2 py-1.5 rounded hover:bg-nexus-hover/30 cursor-pointer transition-colors"
                onClick={() => item.onChange(!item.checked)}
              >
                <span className="flex-1 text-[13px] text-nexus-text">{item.label}</span>
                <Switch checked={item.checked} onChange={item.onChange} label={item.label} />
              </div>
            ))}

            {/* 崩溃后自动重启：规则较长，常驻会占三行，收进悬浮提示；? 图标是入口。
                点 ? 不切换开关（stopPropagation），否则"想看说明"会顺手改掉配置。
                服务与模板共用：模板里存的是"预制值"，从模板添加服务时复制过去。 */}
            <div
              className="flex items-center gap-2.5 px-2 py-1.5 rounded hover:bg-nexus-hover/30 cursor-pointer transition-colors"
              title={crashRestartHint}
              onClick={() => setCrashRestart(v => !v)}
            >
              <span className="flex-1 flex items-center gap-1.5 text-[13px] text-nexus-text">
                崩溃后自动重启
                <span
                  aria-label={crashRestartHint}
                  title={crashRestartHint}
                  onClick={e => e.stopPropagation()}
                  className="inline-flex items-center justify-center w-3.5 h-3.5 rounded-full border border-nexus-muted/40 text-[9px] leading-none text-nexus-muted/70 cursor-help flex-shrink-0"
                >?</span>
              </span>
              <Switch checked={crashRestart} onChange={setCrashRestart} label="崩溃后自动重启" />
            </div>

            {/* 打开按钮：默认关闭。后端/数据库等服务只需要看监听端口，不需要浏览器打开。
                模板也带这项：从模板添加服务时复制给新服务。 */}
            <div
              className="flex items-center gap-2.5 px-2 py-1.5 rounded hover:bg-nexus-hover/30 cursor-pointer transition-colors"
              onClick={() => setOpenEnabled(v => !v)}
            >
              <span className="flex-1 text-[13px] text-nexus-text">允许在浏览器中打开</span>
              <Switch checked={openEnabled} onChange={setOpenEnabled} label="允许在浏览器中打开" />
            </div>
            {openEnabled && (
              <div className="px-2 pt-1 pb-1.5">
                <div className="flex items-center gap-2">
                  <label htmlFor={`${uid}-open-port`} className="text-[12px] text-nexus-muted w-[92px] flex-shrink-0">指定端口</label>
                  <input
                    id={`${uid}-open-port`}
                    type="number"
                    min={0}
                    max={65535}
                    className={`${INPUT_CLS} flex-1 [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none`}
                    value={openPort}
                    onChange={e => setOpenPort(e.target.value)}
                    placeholder="0 = 自动"
                  />
                </div>
                <p className="mt-1 text-[10.5px] text-nexus-muted/60 leading-relaxed">
                  优先打开指定端口；端口漂移且只有一个监听端口时自动跟随。多个监听端口且无法唯一确定时，点击「打开」会让你选择。
                  {mode === 'template' && ' 从该模板添加服务后生效。'}
                </p>
              </div>
            )}

          </div>
            </div>
          )}
        </div>

        {/* ── 重启策略卡片 ──
            低频设置，默认折叠成一行（与「就绪检查 / 开机启动」同一套交互）；
            标题行摘要当前模式与是否配置构建，展开后才显示监听规则与构建命令。 */}
        <div className={cardCls}>
          <button
            type="button"
            className="flex items-center gap-1.5 w-full text-left"
            aria-expanded={restartExpanded}
            onClick={() => setRestartExpanded(v => !v)}
          >
            <svg
              className={`flex-shrink-0 text-nexus-muted transition-transform ${restartExpanded ? 'rotate-90' : ''}`}
              width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round"
            >
              <polyline points="3,1 7,5 3,9" />
            </svg>
            <span className="flex-1 min-w-0 text-[13px] text-nexus-text truncate">重启策略</span>
            {buildCommand.trim() !== '' && (
              <span
                className="flex-shrink-0 text-[10px] leading-[16px] px-1.5 rounded-full bg-nexus-hover/40 text-nexus-muted"
                title={`重启前构建：${buildCommand.trim()}`}
              >
                构建
              </span>
            )}
            <span className="flex-shrink-0 text-[10px] leading-[16px] px-1.5 rounded-full bg-nexus-hover/40 text-nexus-muted">
              {restartModeLabel}
            </span>
          </button>

          {restartExpanded && (
            <div className="mt-3 pt-3 border-t border-nexus-border/30">
              {/* 四段式选择 */}
              <div className="flex bg-nexus-bg rounded-md p-0.5 mb-3">
                {[
                  { v: WATCH_MODE_OFF, label: '关闭' },
                  { v: WATCH_MODE_CONFIRM, label: '确认重启' },
                  { v: WATCH_MODE_AUTO, label: '自动重启' },
                  { v: WATCH_MODE_AI, label: 'AI 修改后' },
                ].map(opt => (
                  <button key={opt.v}
                    className={`flex-1 py-1.5 text-[11px] rounded transition-colors ${
                      restartMode === opt.v
                        ? 'bg-nexus-surface text-nexus-text font-medium shadow-sm'
                        : 'text-nexus-muted hover:text-nexus-text'
                    }`}
                    onClick={() => setRestartMode(opt.v)}
                  >{opt.label}</button>
                ))}
              </div>
              {restartMode > WATCH_MODE_OFF && (
                <div className="space-y-3">
                  <div>
                    <label htmlFor={`${uid}-watch-paths`} className={labelCls}>
                      {restartMode === WATCH_MODE_AI ? '匹配路径' : '监听路径'}
                    </label>
                    <input id={`${uid}-watch-paths`} className={`${INPUT_CLS} font-mono mt-1`} value={watchPaths}
                      // 手动编辑过 = 明确意图：之后改工作目录不再自动重置（见 watchPathsTouchedRef）
                      onChange={e => { watchPathsTouchedRef.current = true; setWatchPaths(e.target.value); }}
                      placeholder='["./server", "./shared"]' />
                  </div>
                  <div>
                    <label htmlFor={`${uid}-watch-include`} className={labelCls}>包含文件</label>
                    <textarea id={`${uid}-watch-include`} className={`${INPUT_CLS} font-mono resize-none mt-1`} rows={3} value={watchInclude}
                      onChange={e => setWatchInclude(e.target.value)}
                      placeholder={'*\n*.ts\n*.tsx\n*.rs\n*.py'} />
                  </div>
                  <div>
                    <label htmlFor={`${uid}-watch-exclude`} className={labelCls}>排除</label>
                    <textarea id={`${uid}-watch-exclude`} className={`${INPUT_CLS} font-mono resize-none mt-1`} rows={4} value={watchExclude}
                      onChange={e => setWatchExclude(e.target.value)}
                      placeholder={'node_modules\n.git\ndist\ntarget'} />
                  </div>
                </div>
              )}

              {/* 重启前构建：与监听模式解耦——任何模式都能配，手动重启也会执行。
                  只在「重启」路径跑；启动/开机启动/崩溃恢复不构建（那些路径只执行启动命令） */}
              <div className="mt-3 pt-3 border-t border-nexus-border/30">
                <label htmlFor={`${uid}-build-command`} className={labelCls}>重启前构建命令</label>
                {/* 与启动命令同口径：构建命令也可能很长，拖拽条在框下方，避开滚动条 */}
                <ResizableTextarea id={`${uid}-build-command`} value={buildCommand}
                  onChange={e => setBuildCommand(e.target.value)}
                  placeholder={'留空 = 不构建。例：mvn clean package -DskipTests'} />
                <div className="flex items-center gap-2 mt-2">
                  <label htmlFor={`${uid}-build-timeout`} className="text-[12px] text-nexus-muted w-[92px] flex-shrink-0">构建超时</label>
                  <input
                    id={`${uid}-build-timeout`}
                    type="number"
                    min={0}
                    className={`${INPUT_CLS} flex-1 [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none`}
                    value={buildTimeout}
                    onChange={e => setBuildTimeout(e.target.value)}
                    placeholder="600"
                  />
                  <span className="text-[11px] text-nexus-muted flex-shrink-0">秒（0 = 不限）</span>
                </div>
              </div>
            </div>
          )}
        </div>

        {/* ── 就绪检查卡片（仅服务；模板不携带） ──
            配置后，运行态不再只按"进程存活 1 秒"判断；项目「全部启动」也会在
            本服务就绪后再启动下一个。默认折叠，低频设置不占纵向空间。 */}
        {mode === 'service' && (
          <div className={cardCls}>
            <button
              type="button"
              className="flex items-center gap-1.5 w-full text-left"
              aria-expanded={healthExpanded}
              onClick={() => setHealthExpanded(v => !v)}
            >
              <svg
                className={`flex-shrink-0 text-nexus-muted transition-transform ${healthExpanded ? 'rotate-90' : ''}`}
                width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round"
              >
                <polyline points="3,1 7,5 3,9" />
              </svg>
              <span className="flex-1 min-w-0 text-[13px] text-nexus-text truncate">服务就绪检查</span>
              <span className="flex-shrink-0 text-[10px] leading-[16px] px-1.5 rounded-full bg-nexus-hover/40 text-nexus-muted">
                {BOOT_CHECK_KIND_SHORT[healthCheckKind]}
              </span>
            </button>

            {healthExpanded && (
              <div className="mt-3 pt-3 border-t border-nexus-border/30 space-y-2">
                <div className="grid grid-cols-4 gap-0.5 bg-nexus-bg rounded-md p-0.5">
                  {(Object.keys(BOOT_CHECK_KIND_LABEL) as BootCheckKind[]).map(k => (
                    <button
                      key={k}
                      type="button"
                      aria-pressed={healthCheckKind === k}
                      title={BOOT_CHECK_KIND_LABEL[k]}
                      className={`py-1.5 text-[11px] rounded whitespace-nowrap transition-colors ${
                        healthCheckKind === k
                          ? 'bg-nexus-surface text-nexus-text font-medium shadow-sm'
                          : 'text-nexus-muted hover:text-nexus-text'
                      }`}
                      onClick={() => setHealthCheckKind(k)}
                    >{BOOT_CHECK_KIND_SHORT[k]}</button>
                  ))}
                </div>
                {healthCheckKind !== 'none' && (
                  <input
                    className={`${INPUT_CLS} font-mono`}
                    value={healthCheckValue}
                    onChange={e => setHealthCheckValue(e.target.value)}
                    placeholder={
                      healthCheckKind === 'delay' ? '等待秒数，例如 5'
                        : healthCheckKind === 'tcp' ? 'host:port，例如 127.0.0.1:3306'
                          : '日志里出现的关键字，例如 ready for connections'
                    }
                  />
                )}
                <p className="text-[10px] text-nexus-muted/50 leading-relaxed">
                  {healthCheckKind === 'none'
                    ? '进程存活超过 1 秒即视为就绪（原有行为）'
                    : healthCheckKind === 'delay'
                      ? '固定等待指定秒数后视为就绪'
                      : healthCheckKind === 'tcp'
                        ? '端口可连接后视为就绪（数据库等依赖服务用这个）'
                        : '日志出现关键字后视为就绪'}
                </p>
                <p className="text-[10px] text-nexus-muted/40 leading-relaxed">
                  本地启动与「全部启动」使用；开机启动的检查在下方「开机启动」卡片单独配置。
                  配置后项目「全部启动」会等本服务就绪再启动下一个；检查超时只标记「启动超时」，不会结束进程。
                  修改后需重启服务生效。
                </p>
              </div>
            )}
          </div>
        )}

        {/* ── 开机启动卡片（仅服务；模板不携带开机语义） ──
            低频设置，默认折叠成一行；展开后才显示开关、说明与全部参数，
            避免长期占用服务编辑面板的纵向空间。 */}
        {mode === 'service' && (
          <div className={cardCls}>
            <button
              type="button"
              className="flex items-center gap-1.5 w-full text-left"
              aria-expanded={bootExpanded}
              onClick={() => setBootExpanded(v => !v)}
            >
              <svg
                className={`flex-shrink-0 text-nexus-muted transition-transform ${bootExpanded ? 'rotate-90' : ''}`}
                width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round"
              >
                <polyline points="3,1 7,5 3,9" />
              </svg>
              <span className="flex-1 min-w-0 text-[13px] text-nexus-text truncate">开机自动启动（登录前）</span>
              <span
                className={`flex-shrink-0 text-[10px] leading-[16px] px-1.5 rounded-full ${
                  bootEnabled ? 'bg-nexus-accent/12 text-nexus-accent' : 'bg-nexus-hover/40 text-nexus-muted'
                }`}
                title={bootEnabled
                  ? `顺序 ${bootOrder} · ${bootCredentialMode === 'password' ? '保存密码' : 'S4U'} · ${BOOT_CHECK_KIND_SHORT[bootCheckKind]}${bootRequired ? ' · 未就绪阻断后续' : ''}`
                  : '当前未启用；展开后可配置'}
              >{bootEnabled ? '已开启' : '已关闭'}</span>
            </button>

            {bootExpanded && (
              <div className="mt-3 pt-3 border-t border-nexus-border/30">
                <div
                  className="flex items-center gap-2.5 px-2 py-1.5 rounded hover:bg-nexus-hover/30 cursor-pointer transition-colors"
                  onClick={() => setBootEnabled(v => !v)}
                >
                  <div className="flex-1 min-w-0">
                    <div className="text-[13px] text-nexus-text">启用开机自动启动</div>
                    <div className="text-[10px] text-nexus-muted/60 mt-0.5">
                      由开机启动器在登录界面拉起；需要先在「设置 &gt; 服务开机启动」安装启动器
                    </div>
                  </div>
                  <Switch checked={bootEnabled} onChange={setBootEnabled} label="开机自动启动" />
                </div>

                {/* 说清“取消开机启动”的边界：它只改变下次开机，不会停掉当前实例 */}
                <p className="text-[10px] text-nexus-muted/50 mt-1.5 leading-relaxed">
                  取消开机启动只影响下次开机，不会停止当前已由启动器运行的实例；
                  如需立即停止，请点服务卡片上的「停止」，停止后即可本地启动。
                </p>

                {bootEnabled && (
              <div className="mt-3 pt-3 border-t border-nexus-border/30 space-y-3">
                <div>
                  <label htmlFor={`${uid}-boot-order`} className={labelCls}>启动顺序</label>
                  <div className="mt-1.5">
                    {/* 步进器：去掉 number 输入框的原生上下箭头，改为左右两个按钮 */}
                    <div className="inline-flex items-stretch h-8 rounded-md border border-nexus-border bg-nexus-bg overflow-hidden focus-within:border-nexus-accent transition-colors">
                      <button
                        type="button"
                        aria-label="启动顺序减一"
                        className="w-8 flex items-center justify-center text-nexus-muted hover:bg-nexus-hover/60 hover:text-nexus-text transition-colors"
                        onClick={() => setBootOrder(v => v - 1)}
                      >
                        <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round">
                          <line x1="2" y1="5" x2="8" y2="5" />
                        </svg>
                      </button>
                      <input
                        id={`${uid}-boot-order`}
                        type="number"
                        className="w-14 bg-transparent text-center text-[13px] text-nexus-text border-x border-nexus-border/70 focus:outline-none [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none"
                        value={bootOrder}
                        onChange={e => setBootOrder(Number(e.target.value) || 0)}
                      />
                      <button
                        type="button"
                        aria-label="启动顺序加一"
                        className="w-8 flex items-center justify-center text-nexus-muted hover:bg-nexus-hover/60 hover:text-nexus-text transition-colors"
                        onClick={() => setBootOrder(v => v + 1)}
                      >
                        <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round">
                          <line x1="5" y1="2" x2="5" y2="8" />
                          <line x1="2" y1="5" x2="8" y2="5" />
                        </svg>
                      </button>
                    </div>
                  </div>
                  <p className="text-[10px] text-nexus-muted/50 mt-1">
                    数字小的先启动；同一凭据模式内所有项目一起排序，与列表展示顺序无关
                  </p>
                </div>
                <div>
                  <span className={labelCls}>凭据模式</span>
                  <div className="flex bg-nexus-bg rounded-md p-0.5 mt-1.5">
                    {([
                      { value: 's4u', label: 'S4U（免密码）' },
                      { value: 'password', label: '保存密码' },
                    ] as const).map(opt => (
                      <button
                        key={opt.value}
                        type="button"
                        aria-pressed={bootCredentialMode === opt.value}
                        className={`flex-1 py-1.5 text-[12px] rounded transition-colors ${
                          bootCredentialMode === opt.value
                            ? 'bg-nexus-surface text-nexus-text font-medium shadow-sm'
                            : 'text-nexus-muted hover:text-nexus-text'
                        }`}
                        onClick={() => setBootCredentialMode(opt.value)}
                      >{opt.label}</button>
                    ))}
                  </div>
                  <p className="text-[10px] text-nexus-muted/50 mt-1 leading-relaxed">
                    {bootCredentialMode === 's4u'
                      ? '无需密码，PIN / 微软账户可用；只能访问本地资源。'
                      : '安装时弹出 Windows 原生凭据框，密码只交给计划任务；可访问网络共享，PIN 不适用。'}
                    {' '}两种模式是两套独立启动器，启动顺序和阻断不跨模式生效。
                  </p>
                </div>
                <div>
                  <span className={labelCls}>就绪检查</span>
                  <div className="grid grid-cols-4 gap-0.5 bg-nexus-bg rounded-md p-0.5 mt-1.5">
                    {(Object.keys(BOOT_CHECK_KIND_LABEL) as BootCheckKind[]).map(k => (
                      <button
                        key={k}
                        type="button"
                        aria-pressed={bootCheckKind === k}
                        title={BOOT_CHECK_KIND_LABEL[k]}
                        className={`py-1.5 text-[11px] rounded whitespace-nowrap transition-colors ${
                          bootCheckKind === k
                            ? 'bg-nexus-surface text-nexus-text font-medium shadow-sm'
                            : 'text-nexus-muted hover:text-nexus-text'
                        }`}
                        onClick={() => setBootCheckKind(k)}
                      >{BOOT_CHECK_KIND_SHORT[k]}</button>
                    ))}
                  </div>
                  {bootCheckKind !== 'none' && (
                    <input
                      className={`${INPUT_CLS} font-mono mt-1.5`}
                      value={bootCheckValue}
                      onChange={e => setBootCheckValue(e.target.value)}
                      placeholder={
                        bootCheckKind === 'delay' ? '等待秒数，例如 5'
                          : bootCheckKind === 'tcp' ? 'host:port，例如 127.0.0.1:3306'
                            : '日志里出现的关键字，例如 ready for connections'
                      }
                    />
                  )}
                  <p className="text-[10px] text-nexus-muted/50 mt-1">
                    {bootCheckKind === 'none'
                      ? '进程起来就继续下一个服务'
                      : bootCheckKind === 'delay'
                        ? '固定等待指定秒数'
                        : bootCheckKind === 'tcp'
                          ? '等端口可连接再启动下一个（MySQL 用这个）'
                          : '等日志出现关键字再启动下一个'}
                  </p>
                </div>
                <div
                  className="flex items-center gap-2.5 px-2 py-1.5 rounded hover:bg-nexus-hover/30 cursor-pointer transition-colors"
                  onClick={() => setBootRequired(v => !v)}
                >
                  <div className="flex-1 min-w-0">
                    <div className="text-[12px] text-nexus-text">未就绪时阻断后续服务</div>
                    <div className="text-[10px] text-nexus-muted/50 mt-0.5">
                      本服务未通过就绪检查时，同一模式下所有后续服务（含其他项目）不再启动
                    </div>
                  </div>
                  <Switch checked={bootRequired} onChange={setBootRequired} label="未就绪时阻断后续服务" />
                </div>
              </div>
                )}
              </div>
            )}
          </div>
        )}

        {/* ── 打开方式卡片（服务即时绑定；模板存默认值随保存提交，从模板添加服务时复制） ── */}
        <div className={cardCls}>
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              className="flex items-center gap-1.5 flex-1 min-w-0 text-left"
              aria-expanded={openToolExpanded}
              onClick={() => { setToolPickerOpen(false); setOpenToolExpanded(v => !v); }}
            >
              <svg
                className={`flex-shrink-0 text-nexus-muted transition-transform ${openToolExpanded ? 'rotate-90' : ''}`}
                width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round"
              >
                <polyline points="3,1 7,5 3,9" />
              </svg>
              <span className="flex-1 min-w-0 text-[13px] text-nexus-text truncate">打开方式</span>
              <span
                className="flex-shrink-0 max-w-[96px] truncate text-[10px] leading-[16px] px-1.5 rounded-full bg-nexus-hover/40 text-nexus-muted"
                title={pickerToolName ?? '未设置'}
              >
                {pickerToolName ?? '未设置'}
              </span>
            </button>
            <button
              className="flex-shrink-0 text-[11px] text-nexus-muted hover:text-nexus-accent rounded px-1.5 py-0.5 hover:bg-nexus-hover/50 transition-colors"
              onClick={() => setShowToolManager(true)}
            >管理工具</button>
          </div>

          {openToolExpanded && (
            <div className="mt-3 pt-3 border-t border-nexus-border/30">
          <button
            ref={pickerAnchorRef}
            onClick={() => {
              if (toolPickerOpen) { setToolPickerOpen(false); return; }
              openToolPicker();
            }}
            className="w-full flex items-center gap-2 px-2.5 py-2 bg-nexus-bg border border-nexus-border rounded-md hover:border-nexus-accent/50 hover:bg-nexus-bg/80 transition-colors text-left"
            title={pickerToolName ? `${pickerToolName} · ${pickerTool?.executable ?? ''}` : '选择打开工具'}
          >
            <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3"
              className={`flex-shrink-0 ${pickerToolId ? 'text-nexus-accent' : 'text-nexus-muted/40'}`}>
              <path d="M2 1h8a1 1 0 011 1v8a1 1 0 01-1 1H2a1 1 0 01-1-1V2a1 1 0 011-1z"/><path d="M1.5 7.5h9M4 7.5V11"/>
            </svg>
            <span className={`flex-1 truncate text-[13px] ${pickerToolId ? 'text-nexus-text' : 'text-nexus-muted/60'}`}>
              {pickerToolName ?? '未设置'}
            </span>
            <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.4"
              className={`flex-shrink-0 text-nexus-muted/50 transition-transform ${toolPickerOpen ? 'rotate-180' : ''}`}>
              <polyline points="2,3.5 5,6.5 8,3.5" />
            </svg>
          </button>
          <p className="text-[10px] text-nexus-muted/50 mt-1.5">
            {mode === 'template'
              ? '作为模板默认值：从模板添加服务时自动带上该绑定'
              : '服务右键菜单将出现「用所选工具打开」，打开其工作目录'}
          </p>
            </div>
          )}
        </div>

        {/* ── 工具命令卡片 ── */}
        <div className={cardCls}>
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              className="flex items-center gap-1.5 flex-1 min-w-0 text-left"
              aria-expanded={toolCommandsExpanded}
              onClick={() => setToolCommandsExpanded(v => !v)}
            >
              <svg
                className={`flex-shrink-0 text-nexus-muted transition-transform ${toolCommandsExpanded ? 'rotate-90' : ''}`}
                width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round"
              >
                <polyline points="3,1 7,5 3,9" />
              </svg>
              <span className="flex-1 min-w-0 text-[13px] text-nexus-text truncate">工具命令</span>
              <span className="flex-shrink-0 text-[10px] leading-[16px] px-1.5 rounded-full bg-nexus-hover/40 text-nexus-muted">
                {toolCommands.length === 0 ? '未配置' : `${toolCommands.length} 个`}
              </span>
            </button>
            <button
              className="flex-shrink-0 p-1 text-nexus-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
              title="添加工具命令"
              onClick={() => { setToolCommandsExpanded(true); setEditingToolCmd(null); setShowToolCmdForm(true); }}
            >
              <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3">
                <line x1="6" y1="2" x2="6" y2="10"/><line x1="2" y1="6" x2="10" y2="6"/>
              </svg>
            </button>
          </div>

          {toolCommandsExpanded && (
            <div className="mt-3 pt-3 border-t border-nexus-border/30">
          {/* 新建表单贴在「+」按钮下方；编辑表单插在对应命令的下方（见列表内） */}
          {showToolCmdForm && !editingToolCmd && (
            <ToolCommandForm
              key="tool-command-new"
              initial={null}
              onSave={handleSaveToolCommand}
              onCancel={() => { setEditingToolCmd(null); setShowToolCmdForm(false); }}
            />
          )}
          {toolCommands.length === 0 ? (
            <div className="text-center py-3">
              <p className="text-[11px] text-nexus-muted/40">暂无工具命令</p>
              <p className="text-[10px] text-nexus-muted/30 mt-0.5">右键服务卡片可快速执行</p>
            </div>
          ) : (
            <div className="space-y-1.5">
              {toolCommands.map((cmd, idx) => (
                <Fragment key={cmd.id}>
                <div
                  className={`group relative rounded-md border transition-all duration-150 ${
                    editingToolCmd?.id === cmd.id
                      ? 'border-nexus-accent/40 bg-nexus-accent/5 shadow-sm'
                      : 'border-nexus-border/20 bg-nexus-bg/40 hover:border-nexus-border/40 hover:bg-nexus-bg/60'
                  }`}
                >
                  <div className="flex items-center gap-2.5 px-2.5 py-2">
                    {/* 命令图标 */}
                    <div className="flex-shrink-0 w-6 h-6 rounded bg-nexus-surface border border-nexus-border/50 flex items-center justify-center">
                      <svg width="12" height="12" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.2" className="text-nexus-muted">
                        <polyline points="1,3 4,5 1,7"/>
                        <line x1="5" y1="7" x2="8" y2="7"/>
                      </svg>
                    </div>

                    {/* 命令信息 */}
                    <div className="flex-1 min-w-0 flex items-baseline gap-2 overflow-hidden">
                      <span className="text-[12px] text-nexus-text font-medium flex-shrink-0 leading-none">{cmd.name}</span>
                      <span title={cmd.command} className="text-[11px] text-nexus-muted/60 font-mono truncate leading-none">{cmd.command}</span>
                    </div>

                    {/* 操作按钮 */}
                    {editingToolCmd?.id !== cmd.id && (
                      <div className="flex items-center gap-1 opacity-0 group-hover:opacity-100 has-[:focus-visible]:opacity-100 transition-opacity">
                        {/* 排序：列表顺序 = 右键菜单顺序。首/尾那侧禁用（点了也是原地不动） */}
                        <button
                          className="p-1.5 text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/50 rounded-md transition-colors disabled:opacity-25 disabled:hover:bg-transparent disabled:hover:text-nexus-muted"
                          title="上移（列表顺序 = 右键菜单顺序）"
                          disabled={idx === 0}
                          onClick={() => moveToolCommand(cmd.id, -1)}
                        >
                          <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3">
                            <path d="M3.5 8.5L7 5l3.5 3.5"/>
                          </svg>
                        </button>
                        <button
                          className="p-1.5 text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/50 rounded-md transition-colors disabled:opacity-25 disabled:hover:bg-transparent disabled:hover:text-nexus-muted"
                          title="下移（列表顺序 = 右键菜单顺序）"
                          disabled={idx === toolCommands.length - 1}
                          onClick={() => moveToolCommand(cmd.id, 1)}
                        >
                          <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3">
                            <path d="M3.5 5.5L7 9l3.5-3.5"/>
                          </svg>
                        </button>
                        <button
                          className="p-1.5 text-nexus-muted hover:text-nexus-accent hover:bg-nexus-accent/10 rounded-md transition-colors"
                          title="编辑"
                          onClick={() => handleEditToolCommand(cmd)}
                        >
                          <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3">
                            <path d="M10 3l1 1-6 6H4v-1l6-6z"/>
                          </svg>
                        </button>
                        <button
                          className="p-1.5 text-nexus-muted hover:text-nexus-error hover:bg-nexus-error/10 rounded-md transition-colors"
                          title="删除"
                          onClick={() => handleDeleteToolCommand(cmd.id)}
                        >
                          <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3">
                            <path d="M4 4l6 6M10 4l-6 6"/>
                          </svg>
                        </button>
                      </div>
                    )}
                  </div>
                </div>
                {/* 编辑表单紧跟对应命令；换一条命令时旧表单卸载、新表单带自己的初始值挂载 */}
                {showToolCmdForm && editingToolCmd?.id === cmd.id && (
                  <ToolCommandForm
                    key={`tool-command-${cmd.id}`}
                    initial={cmd}
                    onSave={handleSaveToolCommand}
                    onDelete={() => { handleDeleteToolCommand(cmd.id); setEditingToolCmd(null); setShowToolCmdForm(false); }}
                    onCancel={() => { setEditingToolCmd(null); setShowToolCmdForm(false); }}
                  />
                )}
                </Fragment>
              ))}
              {/* 顺序只在右键菜单里能看出来，这里写明一次，避免"排了不知道排的是什么" */}
              <p className="text-[10px] text-nexus-muted/30 mt-1.5">列表顺序 = 右键菜单里工具命令的顺序（保存后生效）</p>
            </div>
          )}
            </div>
          )}
        </div>

        {/* ── 高级卡片 ── */}
        <div className={cardCls}>
          <button
            className="flex items-center gap-1.5 w-full text-left text-[11px] font-semibold text-nexus-muted uppercase tracking-wider hover:text-nexus-text"
            onClick={() => setShowAdvanced(!showAdvanced)}
          >
            <svg className={`transition-transform ${showAdvanced ? 'rotate-90' : ''}`} width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round">
              <polyline points="3,1 7,5 3,9" />
            </svg>
            高级
          </button>
          {showAdvanced && (
            <div className="mt-3">
              <div className="flex items-center justify-between">
                <label htmlFor={`${uid}-env`} className={labelCls}>环境变量</label>
                {/* SEC-6：变量值默认遮蔽。服务配置里常放 token/密码（命令日志已掩码，
                    这里此前是明文直接摊在屏幕上——截图/录屏/共享屏幕即泄露）*/}
                <button
                  type="button"
                  className="text-[11px] text-nexus-muted hover:text-nexus-accent transition-colors"
                  onClick={() => setShowEnvValues(v => !v)}
                  title={showEnvValues ? '遮蔽变量值（可防止截图泄露凭据）' : '显示并编辑变量值'}
                >{showEnvValues ? '遮蔽值' : '显示值'}</button>
              </div>
              <textarea
                id={`${uid}-env`}
                className={`${INPUT_CLS} font-mono resize-none mt-1`}
                rows={4}
                value={showEnvValues ? envVars : maskEnvValues(envVars)}
                // 遮蔽态只读：否则用户会在掩码文本上编辑，保存时把掩码写进配置
                readOnly={!showEnvValues}
                onChange={e => setEnvVars(e.target.value)}
                placeholder={'PORT=3000\nNODE_ENV=development'}
                title={showEnvValues ? undefined : '值已遮蔽（点右上「显示值」后可编辑）'}
              />
              {!showEnvValues && envVars.trim() !== '' && (
                <p className="text-[11px] text-nexus-muted mt-1">
                  值已遮蔽，点右上「显示值」后可查看与编辑；保存时始终写真实值
                </p>
              )}
            </div>
          )}
        </div>
      </div>

      {/* 底部 */}
      <div className="p-3 border-t border-nexus-border flex-shrink-0 space-y-2">
        {/* 另存为模板：只有**已保存**的服务才能另存（新建中的还没有 id，后端无从取配置） */}
        {mode !== 'template' && service.id && (
          <button
            className="w-full px-4 py-1.5 text-[12px] text-nexus-accent border border-nexus-accent/40 rounded-md hover:bg-nexus-accent/10 disabled:opacity-40 font-medium transition-colors"
            disabled={savingTemplate}
            onClick={handleSaveAsTemplate}
            title="复制此服务配置到模板库，供其他项目复用"
          >{savingTemplate ? '保存中…' : '☆ 另存为模板'}</button>
        )}
        <button
          className="w-full px-4 py-2 text-[13px] bg-nexus-accent text-white rounded-md hover:bg-nexus-accent-hover disabled:opacity-40 font-medium transition-colors"
          disabled={saving || !name.trim()} onClick={handleSave}>{saving ? '保存中…' : (mode === 'template' ? '保存模板' : '保存配置')}</button>
      </div>

      {/* 打开方式浮层列表（portal 到 body：面板容器 overflow 会裁剪内部 absolute 菜单；宽度与触发器等宽） */}
      {toolPickerOpen && pickerPos && createPortal(
        <div
          ref={toolPickerRef}
          className="fixed z-[70] bg-nexus-surface border border-nexus-border/60 rounded-lg shadow-2xl overflow-hidden"
          style={{ left: pickerPos.left, top: pickerPos.top, width: pickerPos.width }}
        >
          <div className="max-h-[264px] overflow-auto py-1">
            {/* 解绑 */}
            <button
              className={`w-full flex items-center gap-2 px-3 py-2 text-left transition-colors ${
                !pickerToolId ? 'bg-nexus-accent/10' : 'hover:bg-nexus-hover/50'
              }`}
              onClick={() => handleBindTool(null)}
            >
              <span className={`flex-1 text-[12px] ${pickerToolId ? 'text-nexus-muted/70' : 'text-nexus-text font-medium'}`}>
                未设置
              </span>
              {!pickerToolId && (
                <svg width="11" height="11" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.6"
                  className="text-nexus-accent flex-shrink-0">
                  <polyline points="1.5,5.5 4,7.5 8.5,2.5" />
                </svg>
              )}
            </button>
            {openTools.length === 0 && (
              <p className="px-3 py-1.5 text-[11px] text-nexus-muted/40">暂无工具，点右上「管理工具」添加</p>
            )}
            {openTools.map(t => {
              const active = pickerToolId === t.id;
              return (
                <button
                  key={t.id}
                  className={`w-full flex items-center gap-2 px-3 py-1.5 text-left transition-colors ${
                    active ? 'bg-nexus-accent/10' : 'hover:bg-nexus-hover/50'
                  }`}
                  title={t.command}
                  onClick={() => handleBindTool(t.id)}
                >
                  <span className={`text-[12px] truncate flex-1 ${active ? 'text-nexus-text font-medium' : 'text-nexus-text/90'}`}>
                    {t.name}
                  </span>
                  {active && (
                    <svg width="11" height="11" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.6"
                      className="text-nexus-accent flex-shrink-0">
                      <polyline points="1.5,5.5 4,7.5 8.5,2.5" />
                    </svg>
                  )}
                </button>
              );
            })}
          </div>
        </div>,
        document.body,
      )}

      {/* 工具库管理（全局增删改 + 快捷填充） */}
      <ToolsManagerModal open={showToolManager} onClose={() => setShowToolManager(false)} />
    </div>
  );
}

// ── 通用开关 ──────────────────────────────────────────────

/**
 * 行为设置 / 开机启动 / 阻断后续服务三处共用的开关。
 *
 * 可见文字在兄弟节点上，开关自己必须带 aria-label（UX-11：否则读屏只念"开关"）。
 * 鼠标点击走外层行的 onClick，这里只补键盘切换。
 */
function Switch({ checked, onChange, label }: {
  checked: boolean;
  onChange: (next: boolean) => void;
  label: string;
}) {
  return (
    <span
      role="switch"
      aria-label={label}
      aria-checked={checked}
      tabIndex={0}
      onKeyDown={(e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          onChange(!checked);
        }
      }}
      className={`relative flex-shrink-0 w-[34px] h-[18px] rounded-full transition-colors cursor-pointer focus:outline-none focus:ring-2 focus:ring-nexus-accent/40 ${
        checked ? 'bg-nexus-accent' : 'bg-nexus-border'
      }`}
    >
      <span className={`absolute top-[2px] left-[2px] w-[14px] h-[14px] rounded-full bg-white shadow-sm transition-transform ${
        checked ? 'translate-x-[16px]' : ''
      }`} />
    </span>
  );
}

// ── 工具命令表单组件 ──────────────────────────────────────

interface ToolCommandFormProps {
  initial: ToolCommand | null;
  onSave: (cmd: ToolCommand) => void;
  onDelete?: () => void;
  onCancel: () => void;
}

function ToolCommandForm({ initial, onSave, onDelete, onCancel }: ToolCommandFormProps) {
  const [name, setName] = useState(initial?.name ?? '');
  const [cmd, setCmd] = useState(initial?.command ?? '');
  /** 超时（秒）文本：空 = 默认 60；0 = 不限制；正数 = 该秒数 */
  const [timeoutSecs, setTimeoutInput] = useState(
    initial?.timeout_secs != null ? String(initial.timeout_secs) : ''
  );
  /** 表单字段 id 前缀（UX-11），同上：label 必须指向一个真实存在的 id */
  const uid = useId();

  /** 空 → undefined（默认）；非负整数 → 数值；非法输入 → undefined（按默认处理） */
  const parseTimeout = (): number | undefined => {
    const s = timeoutSecs.trim();
    if (s === '') return undefined;
    const n = Number(s);
    if (!Number.isFinite(n) || n < 0) return undefined;
    return Math.floor(n);
  };

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim() || !cmd.trim()) return;
    onSave({
      id: initial?.id ?? crypto.randomUUID(),
      name: name.trim(),
      command: cmd.trim(),
      timeout_secs: parseTimeout(),
    });
  };

  return (
    <form onSubmit={handleSubmit} className="mt-3 space-y-2 p-2.5 bg-nexus-bg/50 rounded-md border border-nexus-border/50">
      <div>
        <label htmlFor={`${uid}-cmd-name`} className="text-[11px] text-nexus-muted">名称</label>
        <input
          id={`${uid}-cmd-name`}
          className={INPUT_CLS}
          value={name}
          onChange={e => setName(e.target.value)}
          placeholder="clean"
          autoFocus
        />
      </div>
      <div>
        <label htmlFor={`${uid}-cmd-command`} className="text-[11px] text-nexus-muted">命令</label>
        {/* 与启动命令同口径：工具命令也可能很长，拖拽条在框下方，避开滚动条 */}
        <ResizableTextarea
          id={`${uid}-cmd-command`}
          value={cmd}
          onChange={e => setCmd(e.target.value)}
          placeholder="mvn clean"
        />
      </div>
      <div>
        <label htmlFor={`${uid}-cmd-timeout`} className="text-[11px] text-nexus-muted">超时（秒）</label>
        <input
          id={`${uid}-cmd-timeout`}
          className={INPUT_CLS}
          value={timeoutSecs}
          onChange={e => setTimeoutInput(e.target.value)}
          placeholder="留空 = 默认 60；0 = 不限制（打包/构建类建议 1800）"
          inputMode="numeric"
        />
      </div>
      <div className="flex items-center justify-between pt-1">
        <div>
          {onDelete && (
            <button
              type="button"
              className="px-3 py-1 text-[11px] text-nexus-error hover:bg-nexus-error/10 rounded transition-colors"
              onClick={onDelete}
            >删除此命令</button>
          )}
        </div>
        <div className="flex gap-2">
          <button
            type="button"
            className="px-3 py-1 text-[11px] text-nexus-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
            onClick={onCancel}
          >取消</button>
          <button
            type="submit"
            className="px-3 py-1 text-[11px] bg-nexus-accent text-white rounded hover:bg-nexus-accent-hover disabled:opacity-40"
            disabled={!name.trim() || !cmd.trim()}
          >{initial ? '更新' : '添加'}</button>
        </div>
      </div>
    </form>
  );
}
