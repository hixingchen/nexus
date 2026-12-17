import { useCallback, useEffect, useRef, useState } from 'react';
import { Modal } from '../ui/Modal';
import { Switch } from '../ui/Switch';
import { MarkdownContent } from '../ui/MarkdownContent';
import { HeightDragHandle, ResizableTextarea } from '../ui/ResizableTextarea';
import { showNotification } from '../ui/Toast';
import {
  aiRulesService,
  type AiRulesHistoryDetail,
  type AiRulesHistoryItem,
  type AiRulesView,
} from '../../services/aiRulesService';
import { reportError, toMessage } from '../../utils/error';

/**
 * 设置 > AI 规则。
 *
 * 规则保存在 Nexus 数据库（唯一事实源），启动 dsh 会话前由后端写进
 * `$DSH_HOME/AGENTS.md` 的管理块——dsh 的用户全局指令入口是固定文件名，
 * 只能这么送进去。块外内容属于用户自有规则，Nexus 不碰；两套规则冲突时
 * 以用户/项目规则为准（同步写入的块头里也写了这句优先级）。
 */

const SOURCE_LABEL: Record<string, string> = {
  default: '内置默认',
  user: '手动保存',
  ai: 'AI 追加',
  restore: '回滚',
};

type PendingConfirm = { kind: 'reset' } | { kind: 'restore'; id: number; reason: string };

/** 历史版本查看状态（懒加载全文：列表里只有预览，避免一次拉几十份全文） */
type HistoryView =
  | { id: number; loading: true }
  | { id: number; loading: false; detail: AiRulesHistoryDetail }
  | { id: number; loading: false; error: string };

export function AiRulesSection() {
  const [rules, setRules] = useState<AiRulesView | null>(null);
  const [draft, setDraft] = useState('');
  const [history, setHistory] = useState<AiRulesHistoryItem[]>([]);
  // 默认预览：规则是"读多改少"的内容，打开先看效果；要改时再切「编辑」
  const [mode, setMode] = useState<'edit' | 'preview'>('preview');
  /** 编辑/预览共用同一高度：拖完后切模式不跳变（高度不落库，重开面板回默认） */
  const [contentHeight, setContentHeight] = useState(320);
  const [viewing, setViewing] = useState<HistoryView | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [confirm, setConfirm] = useState<PendingConfirm | null>(null);
  const [error, setError] = useState<string | null>(null);

  const applyView = useCallback((view: AiRulesView) => {
    setRules(view);
    setDraft(view.content);
  }, []);

  const reloadHistory = useCallback(async () => {
    try {
      setHistory(await aiRulesService.history(20));
    } catch (e) {
      // 历史列表失败不影响主编辑区；只留控制台/后端日志
      reportError('加载 AI 规则历史失败', e, { silent: true });
    }
  }, []);

  useEffect(() => {
    let alive = true;
    void (async () => {
      try {
        const [view, list] = await Promise.all([
          aiRulesService.get(),
          aiRulesService.history(20),
        ]);
        if (!alive) return;
        applyView(view);
        setHistory(list);
      } catch (e) {
        if (!alive) return;
        const message = toMessage(e);
        setError(message);
        reportError('加载 AI 规则失败', e);
      } finally {
        if (alive) setLoading(false);
      }
    })();
    return () => {
      alive = false;
    };
  }, [applyView]);

  const applySaved = useCallback(
    async (view: AiRulesView, successTitle: string) => {
      applyView(view);
      await reloadHistory();
      if (view.last_sync_error) {
        showNotification({
          variant: 'warning',
          title: '规则已保存，但同步到 dsh 失败',
          description: view.last_sync_error,
          duration: 8000,
        });
      } else {
        showNotification({
          title: successTitle,
          description: '下一次启动 AI 会话时生效',
        });
      }
    },
    [applyView, reloadHistory],
  );

  const handleSave = async () => {
    setSaving(true);
    setError(null);
    try {
      const view = await aiRulesService.save(draft, '设置页手动保存');
      await applySaved(view, 'AI 规则已保存');
    } catch (e) {
      const message = toMessage(e);
      setError(message);
      reportError('保存 AI 规则失败', e);
    } finally {
      setSaving(false);
    }
  };

  const handleToggleAuto = async (enabled: boolean) => {
    try {
      const view = await aiRulesService.setAutoOptimize(enabled);
      setRules(view);
      showNotification({
        title: enabled ? '已开启 AI 自动优化' : '已关闭 AI 自动优化',
        description: enabled
          ? 'AI 追加经验规则不再弹确认，但每次变更仍保留历史，可随时回滚'
          : 'AI 追加经验规则前会弹确认',
      });
    } catch (e) {
      reportError('保存自动优化开关失败', e);
    }
  };

  /** 历史版本查看的请求代数：晚到的响应不得覆盖新选择，也不得把已关闭的弹窗重新打开 */
  const historyReqRef = useRef(0);

  const openHistory = async (id: number) => {
    const req = ++historyReqRef.current;
    setViewing({ id, loading: true });
    try {
      const detail = await aiRulesService.historyItem(id);
      if (historyReqRef.current !== req) return;
      setViewing({ id, loading: false, detail });
    } catch (e) {
      if (historyReqRef.current !== req) return;
      setViewing({ id, loading: false, error: toMessage(e) });
    }
  };

  const closeHistory = () => {
    historyReqRef.current += 1; // 令在途响应作废
    setViewing(null);
  };

  const runConfirm = async () => {
    const pending = confirm;
    setConfirm(null);
    if (!pending) return;
    setSaving(true);
    setError(null);
    try {
      const view =
        pending.kind === 'reset'
          ? await aiRulesService.reset()
          : await aiRulesService.restore(pending.id);
      await applySaved(view, pending.kind === 'reset' ? '已恢复默认规则' : '已回滚规则');
    } catch (e) {
      const message = toMessage(e);
      setError(message);
      reportError(pending.kind === 'reset' ? '恢复默认规则失败' : '回滚规则失败', e);
    } finally {
      setSaving(false);
    }
  };

  const dirty = rules !== null && draft !== rules.content;
  const bytes = new TextEncoder().encode(draft).length;
  const viewingDetail = viewing && !viewing.loading && 'detail' in viewing ? viewing.detail : null;
  const viewingError = viewing && !viewing.loading && 'error' in viewing ? viewing.error : null;

  if (loading) {
    return <div className="text-[12px] text-nexus-muted">正在加载 AI 规则…</div>;
  }

  return (
    <div className="space-y-4 pb-2">
      <section>
        <SectionTitle>AI 规则</SectionTitle>
        <div className="px-3 py-2.5 rounded-md border border-nexus-border bg-nexus-bg/30 space-y-2">
          <p className="text-[11.5px] text-nexus-text leading-relaxed">
            规则保存在 Nexus 数据库，对所有项目的 AI 会话生效；启动 dsh 时同步到它的全局指令文件，
            <span className="text-nexus-text"> 只维护管理块</span>，文件里其它内容（你自己的全局规则）不会被覆盖。
            两边冲突时以用户 / 项目级规则为准。
          </p>
          <p className="text-[11px] text-nexus-muted leading-relaxed break-all">
            生效文件：<span className="font-mono">{rules?.effective_path ?? '（未找到 ~/.dsh，无法同步）'}</span>
          </p>
          <p className="text-[11px] leading-relaxed">
            {rules?.last_sync_error ? (
              <span className="text-nexus-error">上次同步失败：{rules.last_sync_error}</span>
            ) : (
              <span className="text-nexus-muted">
                最近同步：{rules?.last_synced_at || '（尚未同步）'}
              </span>
            )}
          </p>
        </div>
      </section>

      <section className="space-y-2">
        <SectionTitle>规则内容</SectionTitle>
        <div className="flex flex-wrap items-center justify-between gap-2">
          {/* 编辑 / 预览：预览走与编辑器 Markdown 预览同一套 marked + DOMPurify */}
          <div className="inline-flex overflow-hidden rounded-md border border-nexus-border">
            {(['edit', 'preview'] as const).map((m) => (
              <button
                key={m}
                type="button"
                aria-pressed={mode === m}
                className={`px-2.5 py-1 text-[11px] transition-colors ${
                  mode === m
                    ? 'bg-nexus-accent/15 text-nexus-accent'
                    : 'text-nexus-muted hover:bg-nexus-hover/40 hover:text-nexus-text'
                }`}
                onClick={() => setMode(m)}
              >
                {m === 'edit' ? '编辑' : '预览'}
              </button>
            ))}
          </div>
          <div className="flex items-center gap-2">
            <span
              className={`text-[11px] tabular-nums ${
                bytes > 32 * 1024 ? 'text-nexus-error' : dirty ? 'text-nexus-warning' : 'text-nexus-muted'
              }`}
            >
              {bytes} / {32 * 1024} 字节{dirty ? ' · 未保存' : ''}
            </span>
            <button
              type="button"
              className="px-3 py-1 text-[12px] text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50 disabled:opacity-40"
              disabled={saving}
              onClick={() => setConfirm({ kind: 'reset' })}
            >
              恢复默认
            </button>
            <button
              type="button"
              className="px-3 py-1 text-[12px] rounded-md bg-nexus-accent/15 text-nexus-accent hover:bg-nexus-accent/25 disabled:opacity-40"
              disabled={saving || !dirty}
              onClick={() => void handleSave()}
            >
              {saving ? '保存中…' : '保存'}
            </button>
          </div>
        </div>
        {mode === 'edit' ? (
          <ResizableTextarea
            ariaLabel="AI 规则内容"
            id="ai-rules-content"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            height={contentHeight}
            onHeightChange={setContentHeight}
            rows={12}
            minHeight={140}
            className="w-full px-2 py-2 text-[11.5px] leading-relaxed text-nexus-text bg-nexus-editor border border-nexus-border rounded outline-none focus:border-nexus-accent"
          />
        ) : (
          <>
            <MarkdownContent
              markdown={draft}
              style={{ height: contentHeight }}
              className="overflow-auto px-4 py-3 bg-nexus-editor border border-nexus-border rounded"
            />
            {/* 预览也保留同一条拖拽条：切换模式时整体高度不变（只是框内滚动），
                预览同样能调高度，且与编辑框共享同一份 contentHeight */}
            <HeightDragHandle
              getStartHeight={() => contentHeight}
              minHeight={140}
              onChange={setContentHeight}
            />
          </>
        )}
        {error && (
          <p className="text-[11px] text-nexus-error leading-relaxed whitespace-pre-wrap break-all">{error}</p>
        )}
        <p className="text-[11px] text-nexus-muted leading-relaxed">
          保存后对下一次启动的 AI 会话生效（运行中的会话不会重读规则）。
          不要把密钥写进规则——规则会作为上下文发给模型。
        </p>
      </section>

      <section>
        <SectionTitle>自动优化</SectionTitle>
        <div className="flex items-center gap-3 px-3 py-2.5 rounded-md border border-nexus-border bg-nexus-bg/30">
          <div className="flex-1 min-w-0">
            <div className="text-[12px] text-nexus-text">AI 可自动追加经验规则</div>
            <div className="text-[11px] text-nexus-muted mt-1 leading-relaxed">
              开启后，AI 在失败 / 返工 / 被纠正时可以直接往「经验规则」节追加一行判据，不再弹确认；
              每次变更仍写入历史，可随时回滚。关闭时追加前会弹确认。
            </div>
          </div>
          <Switch
            checked={rules?.auto_optimize ?? false}
            label="AI 自动优化"
            onChange={(v) => void handleToggleAuto(v)}
          />
        </div>
      </section>

      <section>
        <SectionTitle>历史版本</SectionTitle>
        <div className="max-h-[280px] overflow-auto rounded-md border border-nexus-border bg-nexus-bg/30 divide-y divide-nexus-border/60">
          {history.length === 0 && (
            <div className="px-3 py-2 text-[11px] text-nexus-muted">还没有历史版本</div>
          )}
          {history.map((item) => (
            <div key={item.id} className="px-3 py-2 flex items-start gap-3">
              <div className="flex-1 min-w-0">
                <div className="text-[11.5px] text-nexus-text truncate">
                  #{item.id} · {SOURCE_LABEL[item.source] ?? item.source} · {item.reason || '（未填写原因）'}
                </div>
                <div className="text-[11px] text-nexus-muted leading-relaxed truncate" title={item.preview}>
                  {item.preview || '（空白规则）'}
                </div>
                <div className="text-[10.5px] text-nexus-muted/80 tabular-nums">{item.created_at}</div>
              </div>
              <div className="flex flex-shrink-0 items-center gap-1">
                <button
                  type="button"
                  className="px-2 py-0.5 text-[11px] text-nexus-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50"
                  onClick={() => void openHistory(item.id)}
                >
                  查看
                </button>
                <button
                  type="button"
                  className="px-2 py-0.5 text-[11px] text-nexus-muted hover:text-nexus-text rounded hover:bg-nexus-hover/50 disabled:opacity-40"
                  disabled={saving}
                  onClick={() =>
                    setConfirm({ kind: 'restore', id: item.id, reason: item.reason })
                  }
                >
                  回滚
                </button>
              </div>
            </div>
          ))}
        </div>
      </section>

      {/* 历史版本查看：全文 Markdown 预览（列表里只有截断预览，避免一次拉几十份全文） */}
      <Modal
        open={viewing !== null}
        title={`查看历史版本 #${viewing?.id ?? ''}`}
      onClose={closeHistory}
        width="720px"
      >
        <div className="space-y-3 text-[12px] text-nexus-text">
          {viewingDetail ? (
            <div className="text-[11px] text-nexus-muted">
              {SOURCE_LABEL[viewingDetail.source] ?? viewingDetail.source} ·{' '}
              {viewingDetail.reason || '（未填写原因）'} · {viewingDetail.created_at}
            </div>
          ) : (
            <div className="text-[11px] text-nexus-muted">正在读取…</div>
          )}
          {viewingError && (
            <div className="text-[11px] text-nexus-error leading-relaxed whitespace-pre-wrap break-all">
              {viewingError}
            </div>
          )}
          {viewingDetail && (
            <MarkdownContent
              markdown={viewingDetail.content || '（空白规则）'}
              className="max-h-[55vh] overflow-auto px-4 py-3 bg-nexus-editor border border-nexus-border rounded"
            />
          )}
          <div className="flex justify-end gap-2 pt-1">
            <button
              className="px-3 py-1 text-[12px] text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50"
              onClick={() => setViewing(null)}
            >
              关闭
            </button>
            {viewingDetail && (
              <button
                className="px-3 py-1 text-[12px] rounded-md bg-nexus-accent/15 text-nexus-accent hover:bg-nexus-accent/25 disabled:opacity-40"
                disabled={saving}
                onClick={() => {
                  const target = viewingDetail;
                  setViewing(null);
                  setConfirm({ kind: 'restore', id: target.id, reason: target.reason });
                }}
              >
                回滚到此版本
              </button>
            )}
          </div>
        </div>
      </Modal>

      <Modal
        open={confirm !== null}
        title={confirm?.kind === 'reset' ? '恢复默认规则' : '回滚规则'}
        onClose={() => setConfirm(null)}
      >
        <div className="space-y-3 text-[12px] text-nexus-text leading-relaxed">
          {confirm?.kind === 'reset' ? (
            <p>将用内置默认规则替换当前规则（包括 AI 追加的经验规则）。当前版本会先进入历史，可随时回滚。</p>
          ) : (
            <>
              <p>将把规则回滚到历史版本 #{confirm?.kind === 'restore' ? confirm.id : ''}。</p>
              <p className="text-nexus-muted">
                {confirm?.kind === 'restore' && confirm.reason ? `该版本原因：${confirm.reason}` : '该版本没有填写原因。'}
                当前版本会先进入历史。
              </p>
            </>
          )}
          <p className="text-nexus-muted">下一次启动 AI 会话时生效。</p>
          <div className="flex justify-end gap-2 pt-1">
            <button
              className="px-3 py-1 text-[12px] text-nexus-muted hover:text-nexus-text rounded-md hover:bg-nexus-hover/50"
              onClick={() => setConfirm(null)}
            >
              取消
            </button>
            <button
              className="px-3 py-1 text-[12px] rounded-md bg-nexus-accent/15 text-nexus-accent hover:bg-nexus-accent/25"
              onClick={() => void runConfirm()}
            >
              {confirm?.kind === 'reset' ? '恢复默认' : '回滚'}
            </button>
          </div>
        </div>
      </Modal>
    </div>
  );
}

function SectionTitle({ children }: { children: React.ReactNode }) {
  return (
    <div className="text-[11px] font-semibold text-nexus-muted uppercase tracking-wider mb-2">{children}</div>
  );
}
