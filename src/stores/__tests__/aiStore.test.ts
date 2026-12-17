import { test } from 'node:test';
import assert from 'node:assert/strict';

import { useAiStore } from '../aiStore.ts';
import { aiService } from '../../services/aiService.ts';

/**
 * 方案 A：取消 AI 会话的「全局占用制」——多个项目可各自保留启用记忆；
 * 切到启用过的项目时，唯一的 dsh 会话跟着切过去。
 *
 * 旧行为（occupyAiOn）：启用 B 会把 A 的启用记忆清零 → 切回 A 时面板不开、
 * 要重新点机器人头。这里用最小 stub 替换 aiService.start/stop（不触达 Tauri），
 * 盯住「切换项目后面板是否自动恢复 + 唯一的 dsh 是否切到目标项目」。
 *
 * 注意：`aiOnCache` / `aiPanelCache` 是模块级缓存、只活本次运行，跨用例不重置；
 * 每个用例用不同的 cwd，避免互相干扰。
 */

const startCalls: Array<{ cwd: string | null; name: string | null }> = [];

aiService.start = async (cwd, name = null) => {
  startCalls.push({ cwd, name });
  return {
    running: true,
    url: 'http://localhost:39901',
    pid: 1001,
    cwd,
    runtime: {} as never,
    mcp: { enabled: true, error: null },
  };
};
aiService.stop = async () => {};

function reset(): void {
  startCalls.length = 0;
  useAiStore.setState({
    panelOpen: false,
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
    pendingTarget: null,
  });
}

async function settle(): Promise<void> {
  for (let i = 0; i < 50; i++) {
    if (!useAiStore.getState().starting) return;
    await new Promise((r) => setTimeout(r, 5));
  }
  throw new Error('AI 启动未在预期内收敛');
}

test('启用 B 不再清掉 A：切回 A 自动恢复面板并把 dsh 切回 A', async () => {
  reset();
  const A = 'C:/plan-a/proj-a';
  const B = 'C:/plan-a/proj-b';
  const st = () => useAiStore.getState();

  st().switchProject(A, '项目A');
  assert.equal(st().panelOpen, false, 'A 还没启用过 → 面板关');
  st().togglePanel();
  await settle();
  assert.equal(st().panelOpen, true);
  assert.equal(st().sessionCwd, A);

  // 切到没启用过的 B：面板关；dsh 仍跑在 A（会话保留）
  st().switchProject(B, '项目B');
  assert.equal(st().panelOpen, false);
  st().togglePanel();
  await settle();
  assert.equal(st().sessionCwd, B, '启用 B 后唯一的 dsh 切到 B');

  // 关键回归：旧「占用制」下启用 B 会把 A 的记忆清掉 → 切回 A 时面板不会开；
  // 现在 A 的启用记忆应保留，切回自动恢复并把 dsh 切回 A。
  st().switchProject(A, '项目A');
  assert.equal(st().panelOpen, true, 'A 的启用记忆不应被启用 B 清掉');
  await settle();
  assert.equal(st().sessionCwd, A, '切回 A 后 dsh 跟着切回 A');

  // 再切回 B 同样自动恢复（两个项目可来回切）
  st().switchProject(B, '项目B');
  assert.equal(st().panelOpen, true);
  await settle();
  assert.equal(st().sessionCwd, B);
});

test('stop() 只清当前项目：停 B 不影响切回 A 时自动恢复', async () => {
  reset();
  const A = 'C:/plan-a/stop-a';
  const B = 'C:/plan-a/stop-b';
  const st = () => useAiStore.getState();

  st().switchProject(A, '项目A');
  st().togglePanel();
  await settle();
  st().switchProject(B, '项目B');
  st().togglePanel();
  await settle();
  assert.equal(st().sessionCwd, B);

  await st().stop();
  assert.equal(st().panelOpen, false);
  assert.equal(st().running, false);

  // A 的启用记忆没被 stop(B) 影响 → 切回 A 仍自动恢复
  st().switchProject(A, '项目A');
  assert.equal(st().panelOpen, true);
  await settle();
  assert.equal(st().sessionCwd, A);

  // B 是「点过停止」的 → 不自动弹开，需要重新点图标启用
  st().switchProject(B, '项目B');
  assert.equal(st().panelOpen, false, 'stop 过的项目切回不应自动打开');
});

test('隐藏面板（×）不改启用记忆：切走再切回保持关、但图标仍亮；点图标即复用', async () => {
  reset();
  const A = 'C:/plan-a/hide-a';
  const B = 'C:/plan-a/hide-b';
  const st = () => useAiStore.getState();

  st().switchProject(A, '项目A');
  st().togglePanel();
  await settle();
  st().togglePanel(); // 关闭 = 隐藏
  assert.equal(st().panelOpen, false);
  assert.equal(st().running, true, '关闭面板不停止会话');

  st().switchProject(B, '项目B');
  assert.equal(st().panelOpen, false);
  st().switchProject(A, '项目A');
  assert.equal(st().panelOpen, false, '上次离开时面板是关着的 → 切回不自动弹开');
  assert.equal(st().running, true);
  assert.equal(st().sessionCwd, A, '关面板期间 dsh 没停，切回还是 A');

  // 再点图标：重新打开面板（ensureRunning 同目录复用——后端 ai_start 幂等）
  const before = startCalls.length;
  st().togglePanel();
  await settle();
  assert.equal(st().panelOpen, true);
  assert.equal(startCalls.length, before + 1, 'togglePanel 会调一次 ensureRunning');
});
