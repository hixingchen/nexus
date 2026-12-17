import { test } from 'node:test';
import assert from 'node:assert/strict';

import { shouldSelfHealAiSession, useAiStore } from '../aiStore.ts';
import { aiService } from '../../services/aiService.ts';

/**
 * 多项目 AI 会话池（前端）：
 * - 每个项目一个 dsh 会话，**可同时运行**；启用 / 切换 / 停止只作用于当前 cwd，
 *   不打断别的项目正在跑的会话；
 * - 切到启用过的项目时自动恢复面板并显示该项目的会话（在跑就复用，没跑就启动）；
 * - stop() 只停当前项目；隐藏面板（×）语义不变。
 *
 * 用内存里的 `sessions` Map 模拟后端会话池（后端 `AppState.ai: HashMap<cwd, AiSession>`）：
 * aiService.start / stop / status 全走这个 stub，不触达 Tauri。
 * 注意：aiOnCache / aiPanelCache / aiControls 是模块级缓存、只活本次运行；每个用例用不同
 * 的 cwd，避免互相干扰。
 */

const sessions = new Map<string, string>(); // cwd -> url
const startCalls: string[] = [];
const stopCalls: string[] = [];

aiService.start = async (cwd) => {
  const key = cwd ?? '';
  startCalls.push(key);
  // 后端按 cwd 幂等：同 cwd 已活着 → 复用（URL 不变）；否则分配一个稳定 URL
  if (!sessions.has(key)) {
    sessions.set(key, `http://localhost:39900/${encodeURIComponent(key)}`);
  }
  return {
    running: true,
    url: sessions.get(key)!,
    pid: 1000,
    cwd,
    runtime: {} as never,
    mcp: { enabled: true, error: null },
  };
};

aiService.stop = async (cwd) => {
  const key = cwd ?? '';
  stopCalls.push(key);
  if (key) sessions.delete(key);
  else sessions.clear();
};

aiService.status = async (cwd) => {
  const key = cwd ?? '';
  const url = sessions.get(key) ?? null;
  return {
    running: !!url,
    url,
    pid: url ? 1000 : null,
    cwd: cwd ?? null,
    runtime: {} as never,
    mcp: { enabled: !!url, error: null },
  };
};

aiService.sessions = async () => [...sessions.keys()].map((cwd) => ({ cwd }));

function reset(): void {
  sessions.clear();
  startCalls.length = 0;
  stopCalls.length = 0;
  useAiStore.setState({
    panelOpen: false,
    panelWidth: 560,
    running: false,
    url: null,
    sessionCwd: null,
    currentCwd: null,
    currentName: null,
    starting: false,
    installing: false,
    lastError: null,
    mcpEnabled: false,
    mcpError: null,
    runtimes: {},
    enabled: {},
    liveCwds: [],
  });
}

async function settle(): Promise<void> {
  // 让 refreshRuntime / ensureRunning 的 promise 链跑完（starting 归零后再多等两拍）
  for (let i = 0; i < 40; i++) {
    await new Promise((r) => setTimeout(r, 5));
    if (!useAiStore.getState().starting) {
      await new Promise((r) => setTimeout(r, 5));
      if (!useAiStore.getState().starting) return;
    }
  }
  throw new Error('AI 状态未在预期内收敛');
}

test('两个项目的会话可同时运行，切换不打断任何一个', async () => {
  reset();
  const A = 'C:/multi/proj-a';
  const B = 'C:/multi/proj-b';
  const st = () => useAiStore.getState();

  st().switchProject(A, '项目A');
  await settle();
  assert.equal(st().panelOpen, false, 'A 还没启用过 → 面板关');
  st().togglePanel();
  await settle();
  assert.equal(st().panelOpen, true);
  assert.equal(st().sessionCwd, A);
  assert.equal(sessions.has(A), true, 'A 的 dsh 会话已启动');

  // 切到没启用过的 B：面板关；A 的会话必须继续跑
  st().switchProject(B, '项目B');
  await settle();
  assert.equal(st().panelOpen, false);
  assert.deepEqual(stopCalls, [], '切到别的项目不应停止任何会话');
  assert.equal(sessions.has(A), true, 'A 的 dsh 继续运行');

  // 在 B 点机器人头 → 启动 B 的会话；不是「切换」而是「并存」
  st().togglePanel();
  await settle();
  assert.equal(sessions.has(B), true);
  assert.deepEqual([...sessions.keys()].sort(), [A, B].sort(), '两个项目的 dsh 同时运行');
  assert.deepEqual(stopCalls, [], '启用 B 不打断 A');

  // 切回 A：面板自动恢复；A 仍在跑 → 复用（不再重启），B 继续在后台跑
  const beforeStarts = startCalls.length;
  st().switchProject(A, '项目A');
  assert.equal(st().panelOpen, true, 'A 的启用记忆仍在');
  await settle();
  assert.equal(st().running, true);
  assert.equal(st().sessionCwd, A);
  assert.equal(st().url, sessions.get(A));
  assert.deepEqual(stopCalls, [], '切回 A 同样不停止任何会话');
  assert.equal(sessions.has(B), true, 'B 的会话仍在后台跑');
  assert.ok(startCalls.length > beforeStarts, '切换时会 ensureRunning 目标 cwd（后端同 cwd 幂等复用）');
  // 两边的 session URL 稳定，切来切去不换地址
  assert.equal(sessions.get(A), st().url);
});

test('stop() 只停当前项目的会话，其他项目继续跑', async () => {
  reset();
  const A = 'C:/multi/stop-a';
  const B = 'C:/multi/stop-b';
  const st = () => useAiStore.getState();

  st().switchProject(A, '项目A');
  await settle();
  st().togglePanel();
  await settle();
  st().switchProject(B, '项目B');
  await settle();
  st().togglePanel();
  await settle();
  assert.deepEqual([...sessions.keys()].sort(), [A, B].sort());

  // 在 B 上点停止：只停 B
  await st().stop();
  assert.deepEqual(stopCalls, [B]);
  assert.equal(st().panelOpen, false);
  assert.equal(st().running, false);
  assert.equal(sessions.has(B), false, 'B 已停');
  assert.equal(sessions.has(A), true, 'A 的会话不受影响，继续跑');

  // 切回 A：启用记忆仍在 → 面板自动恢复；A 还在跑 → 直接显示，不重启
  st().switchProject(A, '项目A');
  assert.equal(st().panelOpen, true);
  await settle();
  assert.equal(st().running, true);
  assert.equal(st().url, sessions.get(A));
  assert.deepEqual(stopCalls, [B], '切回 A 没有停任何会话');

  // B 是「点过停止」的 → 切回 B 不自动开
  st().switchProject(B, '项目B');
  await settle();
  assert.equal(st().panelOpen, false, 'stop 过的项目切回不应自动打开');
});

test('重载后（前端无记忆）切到已在跑的项目：对账恢复图标亮暗，点图标复用不重启', async () => {
  reset();
  const A = 'C:/multi/reload-a';
  sessions.set(A, 'http://localhost:39900/existing-a'); // 模拟后端已有在跑会话

  const st = () => useAiStore.getState();
  st().switchProject(A, '项目A');
  await settle();
  assert.equal(st().panelOpen, false, '没有「启用过/面板开着」的记忆 → 面板不自动弹');
  assert.equal(st().running, true, '与后端对账后，图标应亮（runningHere）');
  assert.equal(st().sessionCwd, A);
  assert.equal(st().url, 'http://localhost:39900/existing-a');

  // 点机器人头：打开面板并 ensureRunning → 后端同 cwd 幂等复用（不停不换 URL）
  st().togglePanel();
  await settle();
  assert.equal(st().panelOpen, true);
  assert.equal(st().running, true);
  assert.equal(st().url, 'http://localhost:39900/existing-a');
  assert.deepEqual(stopCalls, []);
});

test('隐藏面板（×）不改启用记忆：切走再切回保持关，但后台会话还在跑', async () => {
  reset();
  const A = 'C:/multi/hide-a';
  const B = 'C:/multi/hide-b';
  const st = () => useAiStore.getState();

  st().switchProject(A, '项目A');
  await settle();
  st().togglePanel();
  await settle();
  st().togglePanel(); // 关闭 = 隐藏
  assert.equal(st().panelOpen, false);
  assert.equal(st().running, true, '关闭面板不停止会话');
  assert.equal(sessions.has(A), true);

  st().switchProject(B, '项目B');
  await settle();
  st().togglePanel();
  await settle();
  st().switchProject(A, '项目A');
  await settle();
  assert.equal(st().panelOpen, false, '上次离开时面板是关着的 → 切回不自动弹开');
  assert.equal(st().running, true, '但 A 的会话没停（后台继续跑）');
  assert.equal(sessions.has(A), true);
  assert.deepEqual(stopCalls, [], '全程没有停止任何会话');
});

test('「切换 AI 会话」：已停但启用过的项目，点了会切过去并重新拉起', async () => {
  reset();
  const A = 'C:/switch/proj-a';
  const B = 'C:/switch/proj-b';
  const st = () => useAiStore.getState();
  st().switchProject(A, '项目A');
  await settle();
  st().togglePanel();
  await settle(); // A 启用并运行
  st().switchProject(B, '项目B');
  await settle();
  st().togglePanel();
  await settle(); // B 启用并运行
  assert.equal(st().enabled[B], true, '启用 B 记入 enabled');
  assert.deepEqual([...st().liveCwds].sort(), [A, B].sort(), 'liveCwds 来自 ai_sessions');

  // 模拟 dsh 升级：后端停掉全部会话并广播 ai-sessions-reset（clearRuntimes + 刷新 liveCwds）
  sessions.clear();
  st().clearRuntimes();
  await st().refreshLiveSessions();
  assert.equal(st().running, false);
  assert.equal(st().enabled[B], true, '升级后启用记忆还在 → 列表里 B 应显示「已停止」');
  assert.deepEqual(st().liveCwds, []);

  // 在切换器里点 B（= markAiOpen + 选中项目）：切过去并自动打开面板、重新拉起
  st().markAiOpen(B);
  st().switchProject(B, '项目B');
  assert.equal(st().panelOpen, true, '点「已停止」的会话应直接打开面板');
  await settle();
  assert.equal(st().running, true);
  assert.equal(sessions.has(B), true, '已停止的会话被重新拉起');
});

test('refreshLiveSessions：页面重载后能从后端发现没访问过的在跑会话', async () => {
  reset();
  const A = 'C:/live/proj-a';
  const B = 'C:/live/proj-b';
  const st = () => useAiStore.getState();
  // 后端已有 A、B 两个会话（前端 runtimes / enabled 都是空的，模拟页面重载后）
  sessions.set(A, 'http://localhost:39900/live-a');
  sessions.set(B, 'http://localhost:39900/live-b');
  await st().refreshLiveSessions();
  assert.deepEqual([...st().liveCwds].sort(), [A, B].sort());
  assert.equal(st().runtimes[A], undefined, '只有 liveCwds，没有逐项目运行态');
});

test('markAiOpen：只改启用/显隐记忆，不改当前项目', async () => {
  reset();
  const A = 'C:/mark/proj-a';
  const st = () => useAiStore.getState();
  st().markAiOpen(A);
  assert.equal(st().enabled[A], true);
  assert.equal(st().currentCwd, null);
  // 随后 switchProject 才会真正切过去并打开面板（见上一条用例）
});

test('shouldSelfHealAiSession：只信当前 store 快照 + currentCwd 对齐；快速切卡片不会误启另一个会话', () => {
  reset();
  const A = 'C:/heal/proj-a';
  const B = 'C:/heal/proj-b';
  const withState = (over: Partial<ReturnType<typeof useAiStore.getState>>) => ({
    ...useAiStore.getState(),
    ...over,
  });
  // 真·崩溃：面板开着、当前是 A、没在跑/启动/无 url/无 error → 该自愈
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: A, panelOpen: true, starting: false, running: false, sessionCwd: null, url: null, lastError: null,
  }), A), true);
  // 快速切到 B 后：store 已是 B 且普通切换收起面板 → 不能给 B 自愈（旧 bug 的触发形态）
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: B, panelOpen: false, starting: false, running: false, sessionCwd: null, url: null, lastError: null,
  }), B), false, '切到 B 后 panelOpen=false → 不该 ensureRunning(B)');
  // 即使仍拿着上一帧的 panelOpen=true，currentCwd 已 B ≠ cwd A → 也拒绝
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: B, panelOpen: true, starting: false, running: false, sessionCwd: null, url: null, lastError: null,
  }), A), false, '过期 cwd / 当前项目已是 B → 不能给 A 自愈');
  // 启动中 / 在跑 / 有 url / 有 error / 面板关着 → 都不自愈
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: A, panelOpen: true, starting: true, running: false, sessionCwd: null, url: null, lastError: null,
  }), A), false, 'starting → 等 start 返回，不自愈');
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: A, panelOpen: true, starting: false, running: true, sessionCwd: A, url: null, lastError: null,
  }), A), false, 'running → 不需要自愈');
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: A, panelOpen: true, starting: false, running: false, sessionCwd: null, url: 'http://x', lastError: null,
  }), A), false, '有 url → 不需要自愈');
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: A, panelOpen: true, starting: false, running: false, sessionCwd: null, url: null, lastError: { code: 'X', message: 'boom' } as never,
  }), A), false, '有 error → 不自动重试');
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: A, panelOpen: false, starting: false, running: false, sessionCwd: null, url: null, lastError: null,
  }), A), false, '面板关着 → 不自愈');
  assert.equal(shouldSelfHealAiSession(withState({
    currentCwd: A, panelOpen: true, starting: false, running: false, sessionCwd: null, url: null, lastError: null,
  }), null), false, 'cwd 为空 → 不自愈');
});
