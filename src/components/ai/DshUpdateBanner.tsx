import { useState } from 'react';
import { formatDshVersion } from '../../utils/dshUpdate';

interface DshUpdateBannerProps {
  /** 最新版本（npm 上的 `@deepseek-ai/dsh`） */
  version: string;
  /** 当前生效版本；未知时为 null */
  current: string | null;
  /** 手动指定的运行时：升级只能在用户自己的环境里做 */
  manual: boolean;
  onView: () => void;
  onSkip: () => void;
}

/**
 * AI 面板顶部的「dsh 有新版本」横幅（B 方案）。
 *
 * 为什么不用全局弹窗/toast：升级会先停当前会话（Windows 文件锁），提示必须出现在
 * 用户正在用 AI 的位置、且随时可以忽略；常驻的入口红点由 `UpdateControl` 与
 * 项目服务区的 AI 开关负责（A 方案）。
 *
 * 关闭（×）只作用于本次渲染：父组件按版本号作 key，换新版本会重新出现；
 * 「跳过此版本」才持久化，且只跳过这一版。
 */
export function DshUpdateBanner({
  version, current, manual, onView, onSkip,
}: DshUpdateBannerProps) {
  const [closed, setClosed] = useState(false);
  if (closed) return null;

  const ver = formatDshVersion(version);
  const cur = current ? formatDshVersion(current) : null;

  return (
    <div className="flex items-center gap-2 px-3 py-1.5 flex-shrink-0 border-b border-nexus-border bg-nexus-warning/10">
      <span className="w-1.5 h-1.5 flex-shrink-0 rounded-full bg-nexus-warning" aria-hidden />
      <span
        className="flex-1 min-w-0 truncate text-[11.5px] text-nexus-text"
        title={`AI 引擎 dsh 有新版本 ${ver}${cur ? `（当前 ${cur}）` : ''}`}
      >
        AI 引擎有新版本 <span className="text-nexus-warning font-medium">{ver}</span>
        {cur && <span className="text-nexus-muted">（当前 {cur}）</span>}
        {manual && (
          <span className="text-nexus-muted"> · 当前为手动指定，请在你的环境自行升级</span>
        )}
      </span>
      {!manual && (
        <button
          className="flex-shrink-0 px-2 py-0.5 text-[11px] rounded border border-nexus-accent/40 text-nexus-accent hover:bg-nexus-accent/15"
          onClick={onView}
        >查看更新</button>
      )}
      <button
        className="flex-shrink-0 px-2 py-0.5 text-[11px] rounded text-nexus-muted border border-nexus-border hover:text-nexus-text hover:border-nexus-text"
        onClick={onSkip}
      >跳过此版本</button>
      <button
        className="flex-shrink-0 w-5 h-5 flex items-center justify-center rounded text-nexus-muted hover:text-nexus-text hover:bg-nexus-hover/60"
        title="关闭（下次启动仍会提示）"
        onClick={() => setClosed(true)}
        aria-label="关闭更新提示"
      >
        <svg width="9" height="9" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.4">
          <line x1="1.5" y1="1.5" x2="8.5" y2="8.5" />
          <line x1="8.5" y1="1.5" x2="1.5" y2="8.5" />
        </svg>
      </button>
    </div>
  );
}
