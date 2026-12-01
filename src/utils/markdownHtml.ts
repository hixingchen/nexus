import { marked } from 'marked';
import DOMPurify, { type Config as PurifyConfig } from 'dompurify';

/**
 * Markdown → 已清洗 HTML 的**唯一入口**。
 *
 * 为什么集中在这一处：渲染点已经有三处（编辑器预览、使用文档、AI 规则预览），
 * 清洗配置一旦分叉，就会分叉在没人看的那一份上——而这是安全边界，不是样式偏好。
 *
 * **`DOMPurify` 不是可选项**：预览内容可能来自克隆的第三方仓库或用户输入的规则，
 * `dangerouslySetInnerHTML` 直接吃它等于把 webview 交给内容。具体地：
 * 打包态 CSP 已经挡住 `<script>`、内联事件、`javascript:` 导航、iframe/object/form，
 * 但 `style-src 'unsafe-inline'` 允许注入 `<style>`（可做 UI 覆盖/伪装）——
 * `FORBID_TAGS: ['style']` 正是为这一条写的；`style` 属性同理必须禁。
 * 另外只放行 HTML profile（不含 SVG/MathML）：预览不需要，而它们带得动脚本向量。
 * `form` 一并禁掉（html profile 白名单里含 form/input/button 等，可渲染假登录框）；
 * **不能顺手把 input 也禁掉**：任务列表 `- [x]` 正常渲染成 input。
 *
 * ⚠️ dev 态没有 CSP（CSP 挂在 tauri:// 资源响应上，dev 文档来自 Vite）：
 * 那一层由 lib.rs 的导航守卫与这里的 DOMPurify 顶上，别按"CSP 已经挡住了"来推 dev 的行为。
 */
export const MARKDOWN_SANITIZE_CONFIG: PurifyConfig = {
  USE_PROFILES: { html: true },
  FORBID_TAGS: ['style', 'form'],
  FORBID_ATTR: ['style'],
};

/** 渲染并清洗；调用方负责决定渲染结果的展示容器与链接处理。 */
export function renderMarkdownHtml(markdown: string): string {
  return DOMPurify.sanitize(
    marked.parse(markdown, { async: false }) as string,
    MARKDOWN_SANITIZE_CONFIG,
  );
}
