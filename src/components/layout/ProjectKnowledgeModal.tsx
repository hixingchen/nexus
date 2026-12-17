import { useCallback, useEffect, useMemo, useState } from 'react';
import { Modal } from '../ui/Modal';
import { SelectMenu } from '../ui/SelectMenu';
import { MarkdownContent } from '../ui/MarkdownContent';
import { showNotification } from '../ui/Toast';
import { pickOpenFile, pickSaveFile } from '../../services/system';
import { knowledgeApi, type ProjectKnowledgeEntry } from '../../services/service';
import { reportError, toMessage } from '../../utils/error';
import {
  isKnowledgeStale,
  KNOWLEDGE_CONTENT_MAX,
  KNOWLEDGE_TITLE_MAX,
  KNOWLEDGE_VERIFY_STALE_DAYS,
} from '../../utils/knowledge';

/**
 * 项目知识库管理：查看 / 新增 / 编辑 / 删除。
 *
 * 知识由 AI 在会话中自动积累（同名 kind+title 更新），这里是用户的**纠正与
 * 管理入口**——不需要用户手动"引用"：会话上下文由 dsh 插件每轮自动注入目录摘要，
 * 详情由 AI 按需读取。知识随项目删除，不随项目复制。
 *
 * 布局：主从两栏（左侧条目列表 + 搜索，右侧查看/编辑），固定高度面板——
 * 与设置面板同一套观感；列表与详情各自滚动，切换条目不改变外框大小。
 */

/** 类别选项（与后端 `core::knowledge::KINDS` 一致） */
const KIND_OPTIONS = [
  { value: 'dependency', label: '依赖' },
  { value: 'startup', label: '启动' },
  { value: 'pitfall', label: '踩坑' },
  { value: 'convention', label: '约定' },
  { value: 'note', label: '笔记' },
] as const;

const KIND_LABEL: Record<string, string> = Object.fromEntries(
  KIND_OPTIONS.map(o => [o.value, o.label]),
);

/** 类别圆点色：不同类别一眼可分（与徽章一起构成列表的视觉层级） */
const KIND_DOT: Record<string, string> = {
  dependency: 'bg-nexus-info',
  startup: 'bg-nexus-success',
  pitfall: 'bg-nexus-error',
  convention: 'bg-nexus-accent',
  note: 'bg-nexus-muted',
};

/** 详情头部徽章：浅底 + 主题色文字（与左栏圆点同一色系） */
const KIND_BADGE: Record<string, string> = {
  dependency: 'bg-nexus-info/10 text-nexus-info',
  startup: 'bg-nexus-success/10 text-nexus-success',
  pitfall: 'bg-nexus-error/10 text-nexus-error',
  convention: 'bg-nexus-accent/10 text-nexus-accent',
  note: 'bg-nexus-hover/50 text-nexus-muted',
};

/** 左栏条目：类别色文字（与左侧色条同一色系；多条目并排时颜色是第一眼线索） */
const KIND_TONE: Record<string, { text: string }> = {
  dependency: { text: 'text-nexus-info' },
  startup: { text: 'text-nexus-success' },
  pitfall: { text: 'text-nexus-error' },
  convention: { text: 'text-nexus-accent' },
  note: { text: 'text-nexus-muted' },
};

/** 铅笔：编辑 */
const PencilIcon = () => (
  <svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinejoin="round">
    <path d="M8 2l2 2-6.5 6.5L1 11l.5-2.5z" />
    <path d="M7 3l2 2" />
  </svg>
);

/** 垃圾桶：删除 */
const TrashIcon = () => (
  <svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round">
    <path d="M2 3h8M4.5 3V2h3v1M3 3l.5 7.5h5L9 3M5 5.5v3M7 5.5v3" />
  </svg>
);

/** 对勾：标记已核实 */
const CheckIcon = () => (
  <svg width="11" height="11" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
    <path d="M2 6.5l2.5 2.5L10 3" />
  </svg>
);

interface Props {
  open: boolean;
  projectId: string;
  projectName: string;
  onClose: () => void;
}

interface Draft {
  kind: string;
  title: string;
  content: string;
}

type Editing = { mode: 'new' } | { mode: 'edit'; id: string };

export function ProjectKnowledgeModal({ open, projectId, projectName, onClose }: Props) {
  const [entries, setEntries] = useState<ProjectKnowledgeEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [search, setSearch] = useState('');
  /** 类别筛选（'all' = 全部）；与搜索是 AND 组合 */
  const [kindFilter, setKindFilter] = useState<string>('all');
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [editing, setEditing] = useState<Editing | null>(null);
  const [draft, setDraft] = useState<Draft>({ kind: 'note', title: '', content: '' });
  /** 编辑视图的「编辑 / 预览」模式（内容支持 Markdown） */
  const [formMode, setFormMode] = useState<'edit' | 'preview'>('edit');
  const [saving, setSaving] = useState(false);
  /** 导入/导出进行中（防重复点） */
  const [ioBusy, setIoBusy] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<ProjectKnowledgeEntry | null>(null);
  /** 摘要预览（null = 未打开）：与 /ai/knowledge 同一份 context_digest */
  const [digest, setDigest] = useState<string | null>(null);
  const [digestLoading, setDigestLoading] = useState(false);
  /** 核实中（防连点） */
  const [verifying, setVerifying] = useState(false);

  const load = useCallback(async () => {
    try {
      const list = await knowledgeApi.list(projectId);
      setEntries(list);
      setError(null);
      return list;
    } catch (e) {
      setError(toMessage(e));
      reportError('加载项目知识失败', e);
      return [];
    } finally {
      setLoading(false);
    }
  }, [projectId]);

  // 打开时重置视图并刷新；关闭时清掉编辑/选中/删除确认（下次从干净的列表开始）
  useEffect(() => {
    if (!open) {
      setEditing(null);
      setSelectedId(null);
      setSearch('');
      setKindFilter('all');
      setDeleteTarget(null);
      setDigest(null);
      return;
    }
    setLoading(true);
    setEditing(null);
    setSearch('');
    setKindFilter('all');
    setDigest(null);
    void load().then((list) => setSelectedId(list[0]?.id ?? null));
  }, [open, load]);

  // 类别筛选 + 搜索（AND）：列表变化后当前选中项不在过滤结果里 → 回到第一条，
  // 右栏不显示被过滤掉的幽灵内容
  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return entries.filter(e => {
      if (kindFilter !== 'all' && e.kind !== kindFilter) return false;
      if (!q) return true;
      return e.title.toLowerCase().includes(q) || e.content.toLowerCase().includes(q);
    });
  }, [entries, search, kindFilter]);

  /** 各类别数量（筛选 chips 用；没出现的类别不渲染 chip） */
  const kindCounts = useMemo(() => {
    const counts = new Map<string, number>();
    for (const e of entries) counts.set(e.kind, (counts.get(e.kind) ?? 0) + 1);
    return counts;
  }, [entries]);

  useEffect(() => {
    if (editing) return;
    if (selectedId && filtered.some(e => e.id === selectedId)) return;
    setSelectedId(filtered[0]?.id ?? null);
  }, [filtered, selectedId, editing]);

  const selected = entries.find(e => e.id === selectedId) ?? null;

  const startNew = () => {
    setDraft({ kind: 'note', title: '', content: '' });
    setFormMode('edit');
    setEditing({ mode: 'new' });
    setDigest(null);
    setError(null);
  };

  const startEdit = (entry: ProjectKnowledgeEntry) => {
    setDraft({ kind: entry.kind, title: entry.title, content: entry.content });
    setFormMode('edit');
    setEditing({ mode: 'edit', id: entry.id });
    setSelectedId(entry.id);
    setDigest(null);
    setError(null);
  };

  /** 摘要预览：显示「每轮注入给 AI 的目录摘要」——与 dsh 插件拉到的同一份 */
  const toggleDigest = async () => {
    if (digestLoading) return;
    if (digest !== null) {
      setDigest(null);
      return;
    }
    setDigestLoading(true);
    try {
      setDigest(await knowledgeApi.previewDigest(projectId));
    } catch (e) {
      reportError('读取 AI 摘要预览失败', e);
    } finally {
      setDigestLoading(false);
    }
  };

  /** 标记「刚核实」：只刷新核实时间（不改内容）；AI 的 stale 判定随之解除 */
  const handleVerify = async () => {
    if (!selected || verifying) return;
    setVerifying(true);
    try {
      await knowledgeApi.verify(projectId, selected.id);
      await load();
    } catch (e) {
      reportError('标记已核实失败', e);
    } finally {
      setVerifying(false);
    }
  };

  /** 导出为 zip：保存对话框（后端弹框，父目录当场记入白名单）→ 生成压缩包 */
  const handleExport = async () => {
    if (ioBusy) return;
    setIoBusy(true);
    try {
      const path = await pickSaveFile({
        purpose: 'exportKnowledge',
        defaultName: `nexus-knowledge-${projectName || 'project'}.zip`,
      });
      if (!path) return; // 用户取消
      const count = await knowledgeApi.exportZip(projectId, path);
      showNotification({ title: '知识库已导出', description: `${count} 条 → ${path}`, duration: 6000 });
    } catch (e) {
      reportError('导出知识库失败', e);
    } finally {
      setIoBusy(false);
    }
  };

  /** 从 zip 导入：合并语义（按 kind+title 更新/新增，不删除现有条目） */
  const handleImport = async () => {
    if (ioBusy) return;
    setIoBusy(true);
    try {
      const path = await pickOpenFile({ purpose: 'importKnowledge' });
      if (!path) return; // 用户取消
      const result = await knowledgeApi.importZip(projectId, path);
      await load();
      const parts = [`新增 ${result.inserted} 条`, `更新 ${result.updated} 条`];
      if (result.skipped > 0) parts.push(`跳过 ${result.skipped} 条`);
      showNotification({
        variant: result.skipped > 0 ? 'warning' : undefined,
        title: '知识库已导入',
        description: result.errors.length > 0
          ? `${parts.join(' · ')}\n${result.errors.slice(0, 3).join('\n')}`
          : parts.join(' · '),
        duration: result.skipped > 0 ? 10000 : 5000,
      });
    } catch (e) {
      reportError('导入知识库失败', e);
    } finally {
      setIoBusy(false);
    }
  };

  const canSave = draft.title.trim() !== '' && draft.content.trim() !== '';

  const save = async () => {
    if (!canSave || saving) return;
    setSaving(true);
    setError(null);
    try {
      // 编辑：按 id 更新原条目（改标题也仍是同一条）；新增：按 kind+title 去重写入。
      // 保存后选中它并回到查看态
      const saved = await knowledgeApi.upsert(
        projectId,
        draft.kind,
        draft.title.trim(),
        draft.content.trim(),
        editing?.mode === 'edit' ? editing.id : undefined,
      );
      setEditing(null);
      setSelectedId(saved.id);
      await load();
    } catch (e) {
      setError(toMessage(e));
      reportError('保存项目知识失败', e);
    } finally {
      setSaving(false);
    }
  };

  const confirmDelete = async () => {
    const target = deleteTarget;
    if (!target || saving) return;
    setSaving(true);
    setError(null);
    try {
      const index = entries.findIndex(e => e.id === target.id);
      await knowledgeApi.remove(target.id);
      setDeleteTarget(null);
      if (editing?.mode === 'edit' && editing.id === target.id) setEditing(null);
      // 删除后选中相邻条目（右栏不留一个已删除的幽灵详情）
      const next = entries[index + 1] ?? entries[index - 1] ?? null;
      setSelectedId(next?.id ?? null);
      await load();
    } catch (e) {
      setError(toMessage(e));
      reportError('删除项目知识失败', e);
    } finally {
      setSaving(false);
    }
  };

  const errorLine = error && (
    <p className="flex-shrink-0 px-4 py-2 text-[11px] text-nexus-error leading-relaxed whitespace-pre-wrap break-all border-b border-nexus-border/40">
      {error}
    </p>
  );

  return (
    <>
      {/* 固定高度：主从两栏各自滚动，切换条目/增删都不改变外框大小 */}
      <Modal
        open={open}
        title={`项目知识库 · ${projectName}`}
        onClose={onClose}
        width="820px"
        height="clamp(440px, calc(100vh - 140px), 660px)"
      >
        <div className="h-full flex gap-3">
          {/* ── 左栏：搜索 + 新增 + 条目列表 ── */}
          <div className="w-[248px] flex-shrink-0 flex flex-col rounded-md border border-nexus-border bg-nexus-bg/20 overflow-hidden">
            <div className="p-2.5 space-y-2 border-b border-nexus-border/50 flex-shrink-0">
              <button
                type="button"
                className="w-full px-3 py-1.5 text-[12px] rounded-md bg-nexus-accent/15 text-nexus-accent hover:bg-nexus-accent/25"
                onClick={startNew}
              >＋ 新增条目</button>
              {/* 导入 / 导出：压缩包（zip），导入为合并语义 */}
              <div className="flex gap-1.5">
                <button
                  type="button"
                  className="flex-1 px-2 py-1 text-[11px] text-nexus-muted border border-nexus-border/60 rounded-md hover:text-nexus-text hover:bg-nexus-hover/40 disabled:opacity-40"
                  disabled={ioBusy}
                  onClick={() => void handleImport()}
                >导入</button>
                <button
                  type="button"
                  className="flex-1 px-2 py-1 text-[11px] text-nexus-muted border border-nexus-border/60 rounded-md hover:text-nexus-text hover:bg-nexus-hover/40 disabled:opacity-40"
                  disabled={ioBusy}
                  onClick={() => void handleExport()}
                >导出</button>
              </div>
              <input
                className="w-full px-2 py-1 text-[11px] bg-nexus-editor border border-nexus-border rounded outline-none focus:border-nexus-accent"
                placeholder="搜索标题 / 内容…"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
              />
              {/* 类别筛选：只列实际存在的类别（带颜色圆点与数量），单选用 */}
              <div className="flex flex-wrap gap-1">
                <button
                  type="button"
                  aria-pressed={kindFilter === 'all'}
                  className={`px-1.5 py-0.5 text-[10px] rounded-full border transition-colors ${
                    kindFilter === 'all'
                      ? 'bg-nexus-accent/15 text-nexus-accent border-nexus-accent/40'
                      : 'text-nexus-muted border-nexus-border/50 hover:text-nexus-text hover:border-nexus-muted/50'
                  }`}
                  onClick={() => setKindFilter('all')}
                >
                  全部 {entries.length}
                </button>
                {KIND_OPTIONS.filter(o => (kindCounts.get(o.value) ?? 0) > 0).map((option) => {
                  const active = kindFilter === option.value;
                  return (
                    <button
                      key={option.value}
                      type="button"
                      aria-pressed={active}
                      className={`flex items-center gap-1 px-1.5 py-0.5 text-[10px] rounded-full border transition-colors ${
                        active
                          ? 'bg-nexus-accent/15 text-nexus-accent border-nexus-accent/40'
                          : 'text-nexus-muted border-nexus-border/50 hover:text-nexus-text hover:border-nexus-muted/50'
                      }`}
                      onClick={() => setKindFilter(active ? 'all' : option.value)}
                    >
                      <span className={`w-1 h-1 rounded-full ${KIND_DOT[option.value] ?? KIND_DOT.note}`} />
                      {option.label} {kindCounts.get(option.value)}
                    </button>
                  );
                })}
              </div>
            </div>
            <div className="flex-1 min-h-0 overflow-auto p-2 space-y-1.5">
              {loading && (
                <div className="px-2 py-2 text-[11px] text-nexus-muted">正在加载…</div>
              )}
              {!loading && filtered.length === 0 && (
                <div className="px-2 py-2 text-[11px] text-nexus-muted/70">
                  {entries.length === 0 ? '还没有知识条目' : '没有匹配的条目'}
                </div>
              )}
              {filtered.map((entry) => {
                const active = !editing && entry.id === selectedId;
                return (
                  <button
                    key={entry.id}
                    type="button"
                    // 每个条目是独立小卡片（与服务卡片同口径的边框+底色）：
                    // 只有底色+极小间距时多条会连成一整块，扫读时分不清边界。
                    // 左侧类别色条 + 彩色类别文字：多条目并排时类别是第一眼线索。
                    // 色条是独立元素而不是 border-left：选中态会改写全部边框颜色，
                    // 用 border 会让类别色被选中色盖掉
                    className={`relative w-full text-left px-2.5 py-2 rounded-md border transition-colors ${
                      active
                        ? 'bg-nexus-accent/10 border-nexus-accent/40'
                        : 'bg-nexus-bg/40 border-nexus-border/60 hover:bg-nexus-bg/70 hover:border-nexus-muted/50'
                    }`}
                    onClick={() => { setSelectedId(entry.id); setEditing(null); setDigest(null); setError(null); }}
                  >
                    <span className={`absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-full ${KIND_DOT[entry.kind] ?? KIND_DOT.note}`} />
                    <span className="flex items-center gap-1.5">
                      <span className={`w-1.5 h-1.5 rounded-full flex-shrink-0 ${KIND_DOT[entry.kind] ?? KIND_DOT.note}`} />
                      <span className={`text-[10px] ${KIND_TONE[entry.kind]?.text ?? KIND_TONE.note.text}`}>
                        {KIND_LABEL[entry.kind] ?? entry.kind}
                      </span>
                      <span className="ml-auto text-[9.5px] text-nexus-muted/50 tabular-nums">
                        {(entry.updated_at || '').slice(0, 10)}
                      </span>
                    </span>
                    <span className={`mt-0.5 block truncate text-[12px] ${active ? 'text-nexus-accent' : 'text-nexus-text'}`}>
                      {entry.title}
                    </span>
                  </button>
                );
              })}
            </div>
            <div className="px-3 py-1.5 border-t border-nexus-border/40 text-[10px] text-nexus-muted/50 flex-shrink-0 flex items-center justify-between gap-2">
              <span>共 {entries.length} 条 · 随项目删除</span>
              <button
                type="button"
                className="text-nexus-accent/80 hover:text-nexus-accent underline underline-offset-2 disabled:opacity-40 flex-shrink-0"
                disabled={digestLoading}
                onClick={() => void toggleDigest()}
              >{digest !== null ? '隐藏 AI 摘要' : '查看 AI 摘要'}</button>
            </div>
          </div>

          {/* ── 右栏：详情 / 编辑表单 / 空态 ── */}
          <div className="flex-1 min-w-0 flex flex-col rounded-md border border-nexus-border bg-nexus-bg/20 overflow-hidden">
            {errorLine}
            {digest !== null ? (
              /* AI 摘要预览：每轮由 dsh 插件注入 system prompt 的目录摘要（与 /ai/knowledge 同源） */
              <div className="flex-1 min-h-0 flex flex-col">
                <div className="px-4 py-2.5 border-b border-nexus-border bg-nexus-bg/30 flex items-center justify-between gap-3 flex-shrink-0">
                  <span className="text-[12px] text-nexus-text font-medium">每轮注入给 AI 的目录摘要</span>
                  <button
                    type="button"
                    className="px-2 py-0.5 text-[11px] text-nexus-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
                    onClick={() => setDigest(null)}
                  >返回条目</button>
                </div>
                <div className="flex-1 min-h-0 overflow-auto px-4 py-3">
                  {digest.trim() === '' ? (
                    <p className="text-[11px] text-nexus-muted">还没有知识条目——摘要为空，不会占 AI 上下文。</p>
                  ) : (
                    <pre className="text-[11px] leading-relaxed text-nexus-text whitespace-pre-wrap break-all font-mono">{digest}</pre>
                  )}
                </div>
                <div className="px-4 py-1.5 border-t border-nexus-border/50 text-[10px] text-nexus-muted/60 flex-shrink-0">
                  与 /ai/knowledge 同源（context_digest）· {Array.from(digest).length} / 6000 字符
                </div>
              </div>
            ) : editing ? (
              /* 编辑视图：表单在固定高度内排布，内容框占满剩余高度 */
              <div className="flex-1 min-h-0 flex flex-col">
                <div className="px-4 py-2.5 border-b border-nexus-border bg-nexus-bg/30 flex items-center justify-between gap-3 flex-shrink-0">
                  <span className="text-[12px] text-nexus-text font-medium">
                    {editing.mode === 'new' ? '新增条目' : '编辑条目'}
                  </span>
                  <span className="text-[10px] text-nexus-muted/70">同类别 + 同名视为同一条事实，保存即更新</span>
                </div>
                <div className="flex-1 min-h-0 flex flex-col gap-3 p-4">
                  <div className="flex items-center gap-2 flex-shrink-0">
                    <span className="text-[11px] text-nexus-muted w-[52px] flex-shrink-0">类别</span>
                    <SelectMenu
                      ariaLabel="知识类别"
                      value={draft.kind as (typeof KIND_OPTIONS)[number]['value']}
                      options={KIND_OPTIONS}
                      onChange={(kind) => setDraft({ ...draft, kind })}
                      // 触发器与浮层同宽（选项都是两字，104 足够）
                      menuMinWidth={104}
                      className="min-w-[104px] justify-between px-2 py-1 text-[12px] bg-nexus-editor border border-nexus-border rounded text-nexus-text-muted outline-none hover:border-nexus-accent/50 focus:border-nexus-accent aria-expanded:border-nexus-accent"
                    />
                  </div>
                  <div className="flex-shrink-0">
                    <div className="flex items-center justify-between gap-2">
                      <label className="text-[11px] text-nexus-muted">标题（一句话事实）</label>
                      <span className="text-[10px] tabular-nums text-nexus-muted/50">
                        {draft.title.length}/{KNOWLEDGE_TITLE_MAX}
                      </span>
                    </div>
                    <input
                      className="mt-0.5 w-full px-2 py-1.5 text-[12px] bg-nexus-editor border border-nexus-border rounded outline-none focus:border-nexus-accent"
                      maxLength={KNOWLEDGE_TITLE_MAX}
                      value={draft.title}
                      onChange={(e) => setDraft({ ...draft, title: e.target.value })}
                      placeholder="例如：先启动 MySQL 再启动 API 服务"
                    />
                  </div>
                  <div className="flex-1 min-h-0 flex flex-col">
                    <div className="flex items-center justify-between gap-2 flex-shrink-0 flex-wrap">
                      <label className="text-[11px] text-nexus-muted">内容（支持 Markdown；本地/测试账号密码可写并注明用途；勿写生产密钥）</label>
                      {/* 编辑 / 预览：预览走与 AI 规则相同的 marked + DOMPurify 渲染 */}
                      <div className="flex items-center gap-2 flex-shrink-0">
                        <span className="text-[10px] tabular-nums text-nexus-muted/50">
                          {draft.content.length}/{KNOWLEDGE_CONTENT_MAX}
                        </span>
                        <div className="inline-flex overflow-hidden rounded-md border border-nexus-border">
                          {(['edit', 'preview'] as const).map((m) => (
                            <button
                              key={m}
                              type="button"
                              aria-pressed={formMode === m}
                              className={`px-2 py-0.5 text-[10.5px] transition-colors ${
                                formMode === m
                                  ? 'bg-nexus-accent/15 text-nexus-accent'
                                  : 'text-nexus-muted hover:bg-nexus-hover/40 hover:text-nexus-text'
                              }`}
                              onClick={() => setFormMode(m)}
                            >{m === 'edit' ? '编辑' : '预览'}</button>
                          ))}
                        </div>
                      </div>
                    </div>
                    {formMode === 'edit' ? (
                      <textarea
                        className="mt-0.5 flex-1 min-h-[96px] w-full px-2 py-1.5 text-[12px] leading-relaxed bg-nexus-editor border border-nexus-border rounded outline-none focus:border-nexus-accent resize-none"
                        maxLength={KNOWLEDGE_CONTENT_MAX}
                        value={draft.content}
                        onChange={(e) => setDraft({ ...draft, content: e.target.value })}
                        placeholder="简短说明：为什么、怎么验证、注意事项（支持列表、代码块等 Markdown）"
                      />
                    ) : (
                      <div className="mt-0.5 flex-1 min-h-0 overflow-auto px-2.5 py-2 bg-nexus-editor border border-nexus-border rounded">
                        <MarkdownContent markdown={draft.content || '*（空白）*'} />
                      </div>
                    )}
                  </div>
                </div>
                <div className="px-4 py-2.5 border-t border-nexus-border/50 flex justify-end gap-2 flex-shrink-0">
                  <button
                    type="button"
                    className="px-3 py-1 text-[12px] text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50"
                    onClick={() => { setEditing(null); setError(null); }}
                  >取消</button>
                  <button
                    type="button"
                    className="px-3 py-1 text-[12px] rounded-md bg-nexus-accent/15 text-nexus-accent hover:bg-nexus-accent/25 disabled:opacity-40"
                    disabled={!canSave || saving}
                    onClick={() => void save()}
                  >{saving ? '保存中…' : editing.mode === 'new' ? '添加' : '保存修改'}</button>
                </div>
              </div>
            ) : selected ? (
              /* 查看视图：头部（徽章 + 标题 + 操作）固定，正文滚动 */
              <div className="flex-1 min-h-0 flex flex-col">
                {/* 头部与正文的分界：实线边框 + 稍深的头部底色（单靠 /40 的细线
                    在深色面板里几乎看不见，标题区与正文会糊成一片） */}
                <div className="px-4 pt-3.5 pb-3 border-b border-nexus-border bg-nexus-bg/30 flex-shrink-0">
                  <div className="flex items-center gap-2">
                    <span className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded-full text-[10px] ${KIND_BADGE[selected.kind] ?? KIND_BADGE.note}`}>
                      <span className="w-1 h-1 rounded-full bg-current" />
                      {KIND_LABEL[selected.kind] ?? selected.kind}
                    </span>
                  <span className="text-[10px] text-nexus-muted/60">
                    {selected.source === 'ai' ? 'AI 记录' : '手动编辑'} · 更新于 {selected.updated_at} · 核实于 {selected.last_verified_at || '—'}
                  </span>
                  {isKnowledgeStale(selected.last_verified_at) && (
                    <span
                      className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-full text-[10px] bg-nexus-warning/10 text-nexus-warning"
                      title={`上次核实：${selected.last_verified_at || '未知'}（超过 ${KNOWLEDGE_VERIFY_STALE_DAYS} 天未核实）`}
                    >⚠ 待核实</span>
                  )}
                </div>
                  <div className="mt-2 flex items-start justify-between gap-3">
                    <h3 className="text-[16px] font-semibold text-nexus-text leading-snug break-words min-w-0">
                      {selected.title}
                    </h3>
                  <div className="flex items-center gap-1.5 flex-shrink-0">
                      <button
                        type="button"
                        className="flex items-center gap-1 px-2.5 py-1.5 text-[11px] rounded-md text-nexus-muted hover:text-nexus-success hover:bg-nexus-success/10 transition-colors disabled:opacity-40"
                        title="我刚确认这条知识仍然成立：刷新核实时间（不改内容）"
                        disabled={verifying}
                        onClick={() => void handleVerify()}
                      >
                        <CheckIcon />
                        {verifying ? '核实中…' : '已核实'}
                      </button>
                      <button
                        type="button"
                        className="flex items-center gap-1 px-2.5 py-1.5 text-[11px] rounded-md bg-nexus-accent/10 text-nexus-accent hover:bg-nexus-accent/20 transition-colors"
                        onClick={() => startEdit(selected)}
                      >
                        <PencilIcon />
                        编辑
                      </button>
                      <button
                        type="button"
                        className="flex items-center gap-1 px-2.5 py-1.5 text-[11px] rounded-md text-nexus-muted hover:text-nexus-error hover:bg-nexus-error/10 transition-colors"
                        title="删除这条知识"
                        onClick={() => setDeleteTarget(selected)}
                      >
                        <TrashIcon />
                        删除
                      </button>
                    </div>
                  </div>
                </div>
                {/* 内容按 Markdown 渲染（与 AI 规则预览同一套 marked + DOMPurify） */}
                <div className="flex-1 min-h-0 overflow-auto px-4 py-3">
                  <MarkdownContent markdown={selected.content} />
                </div>
              </div>
            ) : (
              /* 空态：还没有条目，或条目被搜索过滤掉 */
              <div className="flex-1 flex flex-col items-center justify-center gap-1.5 px-6 text-center">
                <p className="text-[12px] text-nexus-muted">
                  {entries.length === 0 ? '还没有知识条目' : '没有匹配的条目'}
                </p>
                <p className="text-[10.5px] text-nexus-muted/60 leading-relaxed">
                  AI 在会话中发现问题、确认依赖关系后会自动记录；也可以手动新增
                </p>
                {entries.length === 0 && (
                  <button
                    type="button"
                    className="mt-1 px-3 py-1 text-[12px] rounded-md bg-nexus-accent/15 text-nexus-accent hover:bg-nexus-accent/25"
                    onClick={startNew}
                  >新增条目</button>
                )}
              </div>
            )}
          </div>
        </div>
      </Modal>

      {/* 删除确认：与删除服务/模板同一惯例 */}
      <Modal
        open={deleteTarget !== null}
        title="删除知识条目"
        onClose={() => setDeleteTarget(null)}
      >
        <div className="space-y-3 text-[12px] text-nexus-text leading-relaxed">
          <p>
            确定删除 <span className="text-nexus-warning font-medium">「{deleteTarget?.title}」</span> 吗？
          </p>
          <p className="text-nexus-muted">删除后 AI 不再看到这条事实；此操作不可撤销。</p>
          <div className="flex justify-end gap-2 pt-1">
            <button
              type="button"
              className="px-3 py-1 text-[12px] text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50"
              onClick={() => setDeleteTarget(null)}
            >取消</button>
            <button
              type="button"
              className="px-3 py-1 text-[12px] bg-nexus-error text-white rounded-md hover:bg-nexus-error/80 disabled:opacity-40"
              disabled={saving}
              onClick={() => void confirmDelete()}
            >{saving ? '删除中…' : '确认删除'}</button>
          </div>
        </div>
      </Modal>
    </>
  );
}
