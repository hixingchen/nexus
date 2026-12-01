import { useMemo } from 'react';
import { open as openUrl } from '@tauri-apps/plugin-shell';
import { renderMarkdownHtml } from '../../utils/markdownHtml';
import { reportError } from '../../utils/error';

/**
 * 只读 Markdown 渲染块（AI 规则预览 / 历史版本查看共用）。
 *
 * 渲染 + 清洗统一走 `utils/markdownHtml.ts`；链接一律拦下自己分发——
 * 规则内容里的链接同样不能让它导航 webview。相对路径/锚点在没有对应文件上下文时
 * 没有可靠目标，直接忽略。
 */
export function MarkdownContent({
  markdown,
  className = '',
  style,
}: {
  markdown: string;
  className?: string;
  style?: React.CSSProperties;
}) {
  const html = useMemo(() => renderMarkdownHtml(markdown), [markdown]);

  const handleClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const anchor = (e.target as Element | null)?.closest?.('a');
    if (!anchor) return;
    e.preventDefault();
    const href = anchor.getAttribute('href') ?? '';
    if (/^(https?:|mailto:)/i.test(href)) {
      void openUrl(href).catch((err) => reportError('打开链接失败', err));
    }
  };

  return (
    <div
      className={`md-preview ${className}`}
      style={style}
      onClick={handleClick}
      dangerouslySetInnerHTML={{ __html: html }}
    />
  );
}
