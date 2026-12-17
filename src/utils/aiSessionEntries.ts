import type { AiProjectRuntime } from '../stores/aiStore';

/** 「切换 AI 会话」列表里一行的状态 */
export type AiSessionStatus = 'running' | 'starting' | 'error' | 'stopped';

/** 列表只需要项目的这三个字段（把 Project 的其余字段排除在纯函数/测试之外） */
export interface SessionProjectRef {
  id: string;
  name: string;
  path: string;
}

export interface AiSessionEntry extends SessionProjectRef {
  /** 会话 cwd（= project.path；交给 ai.start/stop 的就是它） */
  cwd: string;
  status: AiSessionStatus;
  isCurrent: boolean;
}

/** cwd 比较键：分隔符、大小写、尾斜杠归一（与后端 `cwd_key` 同思路） */
export function normalizeCwdKey(p: string): string {
  return p.trim().replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
}

/**
 * 由「项目列表 + 会话状态」拼出「切换 AI 会话」的条目。
 *
 * 哪些项目算「开着」：
 * - 有会话在跑 / 启动中 / 最近一次启动失败（error）；
 * - 启用过 AI 但当前没在跑（stopped，例如 dsh 升级后全部会话被停）：灰显但可点，点了顺手拉起；
 * - 仅 `liveCwds` 里有（后端说在跑、前端还没访问过——页面重载后的后台会话）：按 running 算。
 * 已停止且未启用（例如用户点过「停止」）的项目不列出。
 * 顺序跟项目列表一致（与左侧列表同一份数据）；当前项目打标 `isCurrent`。
 */
export function buildAiSessionEntries(input: {
  currentCwd: string | null;
  runtimes: Record<string, AiProjectRuntime>;
  enabled: Record<string, boolean>;
  liveCwds: string[];
  projects: SessionProjectRef[];
}): AiSessionEntry[] {
  const { currentCwd, runtimes, enabled, liveCwds, projects } = input;
  const currentKey = currentCwd ? normalizeCwdKey(currentCwd) : null;
  // runtimes 的 key 是切换/启动时的 cwd（通常就是 project.path）：归一化后再查，兜大小写/斜杠差异
  const rtByKey = new Map<string, AiProjectRuntime>();
  for (const [k, rt] of Object.entries(runtimes)) rtByKey.set(normalizeCwdKey(k), rt);
  const enabledKeys = new Set<string>();
  for (const [k, v] of Object.entries(enabled)) if (v) enabledKeys.add(normalizeCwdKey(k));
  const liveKeys = new Set(liveCwds.map(normalizeCwdKey));

  const out: AiSessionEntry[] = [];
  for (const p of projects) {
    const key = normalizeCwdKey(p.path);
    const rt = rtByKey.get(key);
    const on = enabledKeys.has(key);
    let status: AiSessionStatus;
    if (rt?.starting) status = 'starting';
    else if (rt?.running) status = 'running';
    else if (rt?.lastError) status = 'error';
    // 运行时已知「没在跑」时不信可能过期的 liveCwds（停止后 liveCwds 要等下次对账才更新）
    else if (rt) status = 'stopped';
    else if (liveKeys.has(key)) status = 'running';
    else status = 'stopped';
    if (status === 'stopped' && !on) continue; // 停过的项目不上列表
    out.push({ ...p, cwd: p.path, status, isCurrent: currentKey !== null && key === currentKey });
  }
  return out;
}
