import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { ToolCommandResult } from '../../services/service';
import { newModalId, useUiStore } from '../../stores/uiStore';
import { EMPTY_LOGS, tailTextLines, useToolLogStore } from '../../stores/toolLogStore';

/** 默认只渲染最后 N 行（审计：整段非虚拟化 <pre> 在 2MB 输出下仍会卡；更早内容可展开） */
const TAIL_RENDER_LINES = 800;

// 常见退出码 → 中文含义（Unix 约定），未识别返回 null
function describeExitCode(code: number | null): string | null {
  if (code === null) return null;
  const known: Record<number, string> = {
    1: '通用错误',
    2: '用法错误',
    126: '无法执行',
    127: '命令未找到',
    130: '已中断（Ctrl+C）',
  };
  if (known[code]) return known[code];
  // 128+N：被信号 N 终止
  if (code > 128 && code < 192) return `被信号 ${code - 128} 终止`;
  return null;
}

interface Props {
  open: boolean;
  commandName: string;
  /** 本次运行的 id：输出行按它从 store 订阅（50ms 合帧，见 stores/toolLogStore） */
  runId: string | null;
  result: ToolCommandResult | null;
  loading: boolean;
  /** 失败原因（执行失败时展示在弹窗内，不再只靠 3 秒 toast） */
  error?: string | null;
  /** 停止执行（终止进程树）；返回是否成功（「停止并关闭」据此决定关不关窗） */
  onStop?: () => Promise<boolean>;
  /** 关闭弹窗（不停止命令；运行中的命令转入后台，见下方确认条） */
  onClose: () => void;
}

export function ToolCommandResultDialog({ open, commandName, runId, result, loading, error, onStop, onClose }: Props) {
  const outputRef = useRef<HTMLPreElement>(null);
  /** 已请求停止（防重复点击）：命令返回（loading 变 false）后自动复位 */
  const [stopping, setStopping] = useState(false);
  /**
   * 执行中点了关闭（X / 关闭 / Esc / 点遮罩）→ 先问清楚。
   *
   * 关闭本身**不停止命令**，但用户此前无从判断这一点，关闭后命令变成看不见的后台进程，
   * 再执行一遍就会并行两份。确认条把"后台继续 / 停止并关闭"摆到眼前，不再靠猜。
   */
  const [confirmClose, setConfirmClose] = useState(false);
  const [stopAndClosing, setStopAndClosing] = useState(false);
  /** 是否展开全部输出（默认只渲染尾部 TAIL_RENDER_LINES 行） */
  const [showAll, setShowAll] = useState(false);
  /** 遮罩按下/抬起都在遮罩上才算「点遮罩关闭」（防止框内拖选文本松手时误关） */
  const overlayRef = useRef<HTMLDivElement>(null);
  const mouseDownTarget = useRef<EventTarget | null>(null);

  // 订阅本次运行的输出行：只有本组件随合帧重渲染，ProjectDetail 不再被每行输出带动
  const streamedLogs = useToolLogStore(s => (runId ? s.logs[runId] : undefined) ?? EMPTY_LOGS);

  useEffect(() => {
    if (!loading) {
      setStopping(false);
      // 命令在确认条开着的时候结束了：不必再问，直接按"已结束"正常展示
      setConfirmClose(false);
      setStopAndClosing(false);
    }
  }, [loading]);

  // 换一次运行 / 重新打开：回到"只看尾部"
  useEffect(() => {
    setShowAll(false);
  }, [runId, open]);
  // 注意：**不能**在关闭弹窗时 drop 日志——命令可能还在后台跑，输出要继续缓冲，
  // 否则「后台运行」后从指示器/通知再打开就是一片空白。日志由 toolCommandStore.remove 清理。

  // 全文只在"流式行变化 / 结果到达"时拼一次：原实现每次重渲染都 join 最多 2000 行。
  // 超长时默认只拼最后 TAIL_RENDER_LINES 行（更早的内容点「显示全部」再看）。
  const stream = useMemo(() => {
    const all = !loading && result ? (result.output ?? '').split('\n') : streamedLogs;
    return showAll ? { text: all.join('\n'), hidden: 0 } : tailTextLines(all, TAIL_RENDER_LINES);
  }, [loading, result, streamedLogs, showAll]);
  const output = stream.text;

  // 自动滚动到底部（内容变化时）
  useEffect(() => {
    if (outputRef.current) {
      outputRef.current.scrollTop = outputRef.current.scrollHeight;
    }
  }, [output]);

  /** 弹窗栈 id：与 Modal 共用同一套“Esc 只关最上层”语义 */
  const [modalId] = useState(() => newModalId());

  // 全屏遮罩弹窗：打开期间通知全局（AI 面板子 WebView 移出屏幕，防弹窗期间仍可点击）
  useEffect(() => {
    if (!open) return;
    useUiStore.getState().pushModal();
    useUiStore.getState().pushModalId(modalId);
    return () => {
      useUiStore.getState().popModal();
      useUiStore.getState().popModalId(modalId);
    };
  }, [open, modalId]);

  /** 所有关闭入口（X / 关闭 / Esc / 点遮罩）都走这里：执行中先让用户选怎么关 */
  const requestClose = useCallback(() => {
    if (loading && onStop) setConfirmClose(true);
    else onClose();
  }, [loading, onStop, onClose]);

  // Esc 关闭（与 Modal 行为一致）：只关栈顶；执行中先弹确认条，不把命令悄悄丢到后台
  useEffect(() => {
    if (!open) return;
    const handler = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return;
      const stack = useUiStore.getState().modalStack;
      if (stack[stack.length - 1] !== modalId) return;
      requestClose();
    };
    document.addEventListener('keydown', handler);
    return () => document.removeEventListener('keydown', handler);
  }, [open, modalId, requestClose]);

  if (!open) return null;

  return (
    <div
      ref={overlayRef}
      role="dialog"
      aria-modal="true"
      aria-label={commandName}
      className="fixed inset-0 z-[80] flex items-center justify-center bg-black/50"
      onMouseDown={(e) => { mouseDownTarget.current = e.target; }}
      onMouseUp={(e) => {
        if (mouseDownTarget.current === overlayRef.current && e.target === overlayRef.current) requestClose();
        mouseDownTarget.current = null;
      }}
    >
      <div
        className="w-[700px] max-h-[80vh] bg-nexus-bg border border-nexus-border rounded-lg shadow-2xl flex flex-col overflow-hidden"
        style={{ maxWidth: 'calc(100vw - 40px)' }}
        onClick={e => e.stopPropagation()}
      >
        {/* 头部 */}
        <div className="flex items-center justify-between px-4 py-3 border-b border-nexus-border flex-shrink-0">
          <div className="flex items-center gap-2">
            {loading ? (
              <span className="w-[8px] h-[8px] rounded-full bg-nexus-warning animate-pulse" />
            ) : result?.success ? (
              <span className="w-[8px] h-[8px] rounded-full bg-nexus-success" />
            ) : (
              <span className="w-[8px] h-[8px] rounded-full bg-nexus-error" />
            )}
            <span className="text-[13px] text-nexus-text font-medium">{commandName}</span>
            {result && (
              <span className={`text-[11px] px-1.5 py-0.5 rounded ${
                result.success
                  ? 'bg-nexus-success/15 text-nexus-success'
                  : 'bg-nexus-error/15 text-nexus-error'
              }`}>
                {result.success ? '成功' : `失败：${describeExitCode(result.exit_code) ?? `(code ${result.exit_code})`}`}
              </span>
            )}
          </div>
          <button
            aria-label="关闭结果窗口"
            className="w-7 h-7 flex items-center justify-center rounded-lg text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/50"
            onClick={requestClose}
          >
            <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round">
              <path d="M4 4l8 8M12 4l-8 8" />
            </svg>
          </button>
        </div>

        {/* 内容：单框混合输出（与 cmd 终端一致，stdout/stderr 按时间序交错）。
            自身不滚动，交给下面的输出框滚动——否则自动滚到底要跨两层容器 */}
        <div className="flex-1 min-h-0 p-4 flex flex-col">
          {error ? (
            <div className="mb-3 text-[12px] text-nexus-error bg-nexus-error/10 border border-nexus-error/30 rounded-md px-3 py-2 break-all">
              执行失败：{error}
            </div>
          ) : null}
          {stream.hidden > 0 && (
            <div className="mb-2 text-[11px] text-nexus-muted flex items-center gap-2 flex-shrink-0">
              <span>
                仅显示最后 {TAIL_RENDER_LINES} 行（共 {TAIL_RENDER_LINES + stream.hidden} 行，更早输出已折叠）
              </span>
              <button
                className="px-2 py-0.5 rounded border border-nexus-border text-nexus-text hover:bg-nexus-hover/50"
                onClick={() => setShowAll(true)}
              >
                显示全部
              </button>
            </div>
          )}
          {loading ? (
            output ? (
              <pre
                ref={outputRef}
                className="flex-1 min-h-0 bg-[#0d1117] text-[#c9d1d9] text-[12px] leading-relaxed p-3 rounded-md overflow-auto font-mono whitespace-pre-wrap break-all"
              >
                {output}
              </pre>
            ) : (
              <div className="flex items-center justify-center py-8">
                <span className="text-[12px] text-nexus-muted">执行中...</span>
              </div>
            )
          ) : output ? (
            <pre
              ref={outputRef}
              className="flex-1 min-h-0 bg-[#0d1117] text-[#c9d1d9] text-[12px] leading-relaxed p-3 rounded-md overflow-auto font-mono whitespace-pre-wrap break-all"
            >
              {output}
            </pre>
          ) : (
            <div className="text-[12px] text-nexus-muted text-center py-4">
              {result ? '命令执行完成，无输出' : '等待执行...'}
            </div>
          )}
        </div>

        {/* 底部：执行中可停止（终止进程树）；长构建类命令不必等到超时。
            执行中点关闭会先切到确认条（见上），把"后台继续 / 停止并关闭"说清楚 */}
        {confirmClose ? (
          <div className="flex items-center gap-2 px-4 py-3 border-t border-nexus-warning/40 bg-nexus-warning/5 flex-shrink-0">
            <span className="flex-1 text-[12px] text-nexus-text">
              命令仍在执行，关闭窗口不会停止它。
            </span>
            <button
              className="px-3 py-1.5 text-[12px] text-nexus-text-muted rounded hover:bg-nexus-hover/50"
              disabled={stopAndClosing}
              onClick={() => setConfirmClose(false)}
            >取消</button>
            <button
              className="px-3 py-1.5 text-[12px] bg-nexus-surface text-nexus-text rounded hover:bg-nexus-hover/50 disabled:opacity-40"
              disabled={stopAndClosing}
              onClick={onClose}
            >后台运行</button>
            <button
              className="px-3 py-1.5 text-[12px] text-nexus-error border border-nexus-error/40 rounded hover:bg-nexus-error/10 disabled:opacity-40 disabled:cursor-not-allowed"
              disabled={stopAndClosing}
              onClick={async () => {
                if (!onStop) { onClose(); return; }
                setStopAndClosing(true);
                const ok = await onStop();
                setStopAndClosing(false);
                // 停止失败（进程没杀掉）就留在弹窗里，用户还能继续看输出/再试
                if (ok) onClose();
              }}
            >{stopAndClosing ? '停止中…' : '停止并关闭'}</button>
          </div>
        ) : (
          <div className="flex items-center justify-end gap-2 px-4 py-3 border-t border-nexus-border flex-shrink-0">
            {loading && onStop && (
              <button
                className="px-4 py-1.5 text-[12px] text-nexus-error border border-nexus-error/40 rounded hover:bg-nexus-error/10 disabled:opacity-40 disabled:cursor-not-allowed"
                disabled={stopping}
                onClick={() => { setStopping(true); void onStop(); }}
              >
                {stopping ? '停止中…' : '停止命令'}
              </button>
            )}
            <button
              className="px-4 py-1.5 text-[12px] bg-nexus-surface text-nexus-text rounded hover:bg-nexus-hover/50"
              onClick={requestClose}
            >
              关闭
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
