/**
 * Nexus 会话级 dsh 插件：把「项目现场摘要 + 上一轮 AI 改动后的自检 + 知识库目录」
 * 注入每一轮模型上下文。
 *
 * Nexus 用 `--patch` 把本文件挂进 dsh 会话，配置为：
 *   { url: 'http://127.0.0.1:<port>/ai/knowledge', token }
 *
 * 为什么用 systemPrompt.context 而不是让模型自己调工具：用户不应该需要记得
 * "先查知识库/先查运行状态"。这里注册一个**动态上下文**（每次组装提示时求值），
 * 并在每次 `system-prompt/assemble` 时异步刷新缓存——用户任何问题都天然带着
 * 现场与知识目录；详情由模型按需调用 MCP 的 get_project_knowledge / get_running。
 *
 * dsh 只在上下文内容变化时提交新快照（按内容深度比较），所以服务端文本
 * 必须保持"状态不变则逐字节不变"（时间只用状态自身的失败时刻，不用生成时刻）。
 *
 * 注入失败（Nexus 未就绪、超时、无绑定项目）一律静默：注入是增强，不是依赖。
 */

export const name = 'nexus-project-knowledge';

/** 依赖的 Cordis 服务（systemPrompt 缺失时插件不加载） */
export const inject = ['systemPrompt'];

/** 上下文条目的名字（与 assemble 中的查找保持一致） */
const CONTEXT_NAME = 'nexus-project-knowledge';

/**
 * 摘要上限（字符）：注入是会话成本，异常大文本直接截断。
 * 服务端三段内容都有硬上限（知识 30 条 × 标题/摘要各 120 字，现场 30 个服务，
 * 自检最多 2 段错误摘录 × 3KB），20000 足以容纳三段的最坏组合，这个上限只防异常。
 * 真触发时显式标出——静默截断会让模型以为看全了。
 */
const MAX_CHARS = 20000;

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
      let text = String((await response.text()) || '');
      if (text.length > MAX_CHARS) {
        text = `${text.slice(0, MAX_CHARS)}\n…[注入内容超长，已截断]`;
      }
      cached = text;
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
