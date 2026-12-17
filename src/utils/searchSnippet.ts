/** 命中片段中的一个分段：`hit` = 是否属于搜索词命中 */
export interface SnippetPart {
  text: string;
  hit: boolean;
}

/**
 * 把搜索片段按查询词切成「命中 / 未命中」交替的分段。
 *
 * 旧实现只对原串算一次 `lower`，循环里却拿还留在原串坐标系的下标去索引越来越短的
 * `rest`——从第 2 处命中起高亮全部错位（文本拼接结果碰巧不变，很难看出来）。
 * 这里每轮都对 `rest` 重新折叠大小写，坐标始终自洽。
 */
export function splitSnippet(snippet: string, query: string): SnippetPart[] {
  if (!query) return [{ text: snippet, hit: false }];
  const qLower = query.toLowerCase();
  const parts: SnippetPart[] = [];
  let rest = snippet;
  while (true) {
    const pos = rest.toLowerCase().indexOf(qLower);
    if (pos === -1) {
      if (rest) parts.push({ text: rest, hit: false });
      break;
    }
    if (pos > 0) parts.push({ text: rest.slice(0, pos), hit: false });
    parts.push({ text: rest.slice(pos, pos + qLower.length), hit: true });
    rest = rest.slice(pos + qLower.length);
    if (parts.length > 40) {
      // 防御：极端重复命中
      if (rest) parts.push({ text: rest, hit: false });
      break;
    }
  }
  return parts;
}
