import { test } from 'node:test';
import assert from 'node:assert/strict';

import { useAiStore } from '../aiStore.ts';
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
