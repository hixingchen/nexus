/**
 * Nexus 会话级 dsh 插件：把当前项目的知识库目录注入每一轮模型上下文。
 *
 * Nexus 用 `--patch` 把本文件挂进 dsh 会话，配置为：
 *   { url: 'http://127.0.0.1:<port>/ai/knowledge', token }
 *
 * 为什么用 systemPrompt.context 而不是让模型自己调工具：用户不应该需要记得
 * "先查知识库"。这里注册一个**动态上下文**（每次组装提示时求值），并在每次
 * `system-prompt/assemble` 时异步刷新缓存——用户任何问题都天然带着知识目录，
 * 详情由模型按需调用 MCP 的 get_project_knowledge。
 *
 * 注入失败（Nexus 未就绪、超时、无绑定项目）一律静默：知识库是增强，不是依赖。
 */

export const name = 'nexus-project-knowledge';

/** 依赖的 Cordis 服务（systemPrompt 缺失时插件不加载） */
export const inject = ['systemPrompt'];

/** 上下文条目的名字（与 assemble 中的查找保持一致） */
const CONTEXT_NAME = 'nexus-project-knowledge';

/** 摘要上限（字符）：注入是每轮成本，异常大文本直接截断 */
const MAX_CHARS = 6000;

/** 缓存新鲜期：同一轮内多次组装不重复请求 */
const FRESH_MS = 5000;

export function apply(ctx, config) {
  const url = String(config?.url || '');
  const token = String(config?.token || '');
  if (!url || !token) return;

  let cached = '';
  let cachedAt = 0;

  const fetchDigest = async (signal) => {
    if (Date.now() - cachedAt < FRESH_MS) return;
    try {
      const init = {
        method: 'POST',
        headers: { authorization: `Bearer ${token}` },
      };
      if (signal) init.signal = signal;
      else {
        try {
          init.signal = AbortSignal.timeout(1500);
        } catch {
          /* 老 Node 没有 AbortSignal.timeout */
        }
      }
      const response = await fetch(url, init);
      if (!response.ok) return;
      const text = await response.text();
      cached = String(text || '').slice(0, MAX_CHARS);
      cachedAt = Date.now();
    } catch {
      /* 注入失败不影响会话；下一轮再试 */
    }
  };

  // 静态注册条目（text 为同步 provider）；实际内容由 assemble 时刷新
  try {
    ctx.systemPrompt.context({
      name: CONTEXT_NAME,
      order: 2000,
      interpolate: false,
      text: () => cached,
    });

    ctx.on('system-prompt/assemble', async (_assembly, context, next) => {
      const assembly = await next();
      await fetchDigest(context?.signal);
      if (!cached) return assembly;
      const contexts = assembly?.contexts;
      if (!Array.isArray(contexts)) return assembly;
      const entry = contexts.find((item) => item?.name === CONTEXT_NAME);
      if (entry) entry.text = cached;
      else contexts.push({ name: CONTEXT_NAME, text: cached, interpolate: false });
      return assembly;
    });
  } catch {
    /* 注册失败（dsh 版本不兼容）：插件静默不生效，不影响会话 */
    return;
  }

  void fetchDigest();
}
