/**
 * dsh 子 WebView 的外链接管脚本（文档创建时注入，每次导航重新执行）。
 *
 * 为什么需要：dsh Chat 的 HTTP(S) 链接是 `<a target="_blank">` + React `onClick`
 * （`preventDefault` 后调 `openExternalLink`），只有两条路，在嵌入场景都不通：
 * - **侧边栏内置浏览器**：sandbox iframe。GitHub 等站点用
 *   `X-Frame-Options: deny` / `frame-ancestors 'none'` 拒绝被嵌，点开只有空白；
 * - **新标签页**：`window.open`。wry 在未注册 new-window 处理器时直接
 *   `SetHandled(true)` 静默拒绝，点了没有任何反应、也没有日志。
 *
 * 这里在**捕获阶段**接管外站链接，改用 `window.open` 交给 Rust 侧
 * `on_new_window` 打开系统默认浏览器。环回地址（localhost / 127.0.0.1 / ::1）
 * 仍交给 dsh —— 会话、文件等应用内目标不该被甩到浏览器。
 *
 * 注入范围是主文档（不注入子 frame）：侧边栏浏览器 iframe 内的链接应留在
 * iframe 内跳转，那是内置浏览器的本职。
 */
(() => {
  const externalHref = (raw) => {
    let url;
    try {
      url = new URL(raw, location.href);
    } catch {
      return null;
    }
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return null;
    const host = url.hostname;
    if (host === 'localhost' || host === '127.0.0.1' || host === '[::1]' || host === '::1') {
      return null;
    }
    return url.href;
  };

  document.addEventListener(
    'click',
    (event) => {
      // 修饰键/非左键留给原生 target=_blank 路径（同样会走 Rust 侧的新窗口处理）
      if (event.defaultPrevented || event.button !== 0) return;
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      const target = event.target instanceof Element ? event.target.closest('a[href]') : null;
      if (!target) return;
      const href = externalHref(target.href || target.getAttribute('href') || '');
      if (!href) return;
      // 必须抢在 React 的 onClick 之前：dsh 的处理器会把链接送去侧边栏 iframe。
      event.preventDefault();
      event.stopImmediatePropagation();
      window.open(href, '_blank', 'noopener,noreferrer');
    },
    true,
  );
})();
