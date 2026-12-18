import { useEffect, useState } from 'react';
import { Modal } from '../ui/Modal';
import { MarkdownContent } from '../ui/MarkdownContent';
import { aiService, type AiInjectionPreview } from '../../services/aiService';
import { reportError, toMessage } from '../../utils/error';

interface Props {
  open: boolean;
  /** 当前项目 id；null = 还没选项目 */
  projectId: string | null;
  onClose: () => void;
}

/**
 * 「本轮注入」查看：把 AI 每轮拿到的上下文原样摆出来——
 * 运行现场摘要 + 上一轮自检 + 项目知识目录，外加当前 AI 规则版本与同步状态。
 *
 * 数据来自后端 `get_ai_injection_preview`：与 `/ai/knowledge` 共用
 * `compose_injected_context`（同一套拼接规则），所以这里看到的全文就是 dsh 下一轮
 * 会收到的文本（现场摘要/知识目录按当前状态重建；自检取当前项目会话的槽位）。
 * 排查「AI 怎么没看到 / 理解错」时先看这里。
 */
export function AiInjectionModal({ open, projectId, onClose }: Props) {
  const [data, setData] = useState<AiInjectionPreview | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 默认用 Markdown 预览（标题/列表/表格好读）；排查「AI 实际收到的原文」时切到原文 */
  const [view, setView] = useState<'preview' | 'source'>('preview');

  useEffect(() => {
    if (!open) return;
    setView('preview');
    if (!projectId) {
      setData(null);
      setError(null);
      return;
    }
    let alive = true;
    setLoading(true);
    setError(null);
    void aiService.getInjectionPreview(projectId)
      .then((d) => { if (alive) setData(d); })
      .catch((e) => {
        if (!alive) return;
        setError(toMessage(e));
        reportError('读取本轮注入内容失败', e);
      })
      .finally(() => { if (alive) setLoading(false); });
    return () => { alive = false; };
  }, [open, projectId]);

  const partCount = (text: string) => `${Array.from(text).length} 字符`;
  const rules = data?.rules ?? null;

  return (
    <Modal
      open={open}
      title="本轮注入给 AI 的内容"
      onClose={onClose}
      width="720px"
      height="clamp(440px, calc(100vh - 120px), 680px)"
    >
      <div className="h-full flex flex-col gap-2 text-[11px]">
        {error && (
          <p className="flex-shrink-0 px-3 py-2 rounded-md bg-nexus-error/10 text-nexus-error leading-relaxed whitespace-pre-wrap break-all">
            {error}
          </p>
        )}
        {!projectId ? (
          <div className="flex-1 flex items-center justify-center text-nexus-muted">先打开一个项目</div>
        ) : loading && !data ? (
          <div className="flex-1 flex items-center justify-center text-nexus-muted">正在读取…</div>
        ) : data ? (
          <>
            <div className="flex-shrink-0 flex items-start justify-between gap-3">
              <div className="min-w-0 text-nexus-muted leading-relaxed">
                <span className="text-nexus-text">{data.project_name}</span> · 共{' '}
                <span className="text-nexus-text tabular-nums">{data.total_chars}</span> 字符
                <span className="text-nexus-muted/70">
                  （现场 {partCount(data.scene)} · 上轮自检 {partCount(data.self_check)} · 知识目录 {partCount(data.knowledge)}）
                </span>
                <div className="text-[10px] text-nexus-muted/60 mt-0.5">
                  与 /ai/knowledge 同源：dsh 每轮组装提示时拉取的就是这份全文（现场摘要与知识目录按当前状态重建；
                  自检为当前项目会话的上一轮结果，没有则省略）。
                </div>
              </div>
              <div className="inline-flex overflow-hidden rounded-md border border-nexus-border flex-shrink-0">
                {(['preview', 'source'] as const).map((m) => (
                  <button
                    key={m}
                    type="button"
                    aria-pressed={view === m}
                    className={`px-2 py-0.5 text-[10.5px] transition-colors ${
                      view === m
                        ? 'bg-nexus-accent/15 text-nexus-accent'
                        : 'text-nexus-muted hover:bg-nexus-hover/40 hover:text-nexus-text'
                    }`}
                    onClick={() => setView(m)}
                  >{m === 'preview' ? '预览' : '原文'}</button>
                ))}
              </div>
            </div>

            <div className={`flex-1 min-h-0 overflow-auto rounded-md border border-nexus-border bg-nexus-editor ${
              view === 'preview' ? 'px-4 py-3' : 'px-3 py-2'
            }`}>
              {data.text.trim() === '' ? (
                <p className="text-nexus-muted">当前没有可注入的内容（无运行服务、无自检、无知识条目）。</p>
              ) : view === 'preview' ? (
                <MarkdownContent markdown={data.text} />
              ) : (
                <pre className="text-[11px] leading-relaxed text-nexus-text whitespace-pre-wrap break-all font-mono">{data.text}</pre>
              )}
            </div>

            {rules && (
              <div className="flex-shrink-0 rounded-md border border-nexus-border bg-nexus-bg/30 px-3 py-2 leading-relaxed">
                <div className="flex items-center justify-between gap-2 mb-0.5">
                  <span className="text-nexus-text">AI 规则（全局）</span>
                  <span className="text-[10px] text-nexus-muted/60">启动会话前同步进 AGENTS.md · 「设置 &gt; AI 规则」可看历史 / 回滚</span>
                </div>
                <div className="text-nexus-muted">
                  {rules.content_chars} 字符
                  {' · '}
                  {rules.version_id != null ? `版本 #${rules.version_id}（${rules.version_created_at}）` : '无历史版本'}
                  {' · '}
                  最近同步：{rules.last_synced_at || '（尚未同步）'}
                </div>
                {rules.last_sync_error && (
                  <div className="text-nexus-error mt-0.5 whitespace-pre-wrap break-all">
                    上次同步失败：{rules.last_sync_error}
                  </div>
                )}
              </div>
            )}
          </>
        ) : null}
      </div>
    </Modal>
  );
}
