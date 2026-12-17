import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  buildAiSessionEntries,
  normalizeCwdKey,
  type SessionProjectRef,
} from '../aiSessionEntries.ts';
import type { AiProjectRuntime } from '../../stores/aiStore.ts';

/** 「切换 AI 会话」列表的数据拼装：哪些项目算「开着」、状态优先级、顺序/当前标记。 */

const P = (id: string, name: string, path: string): SessionProjectRef => ({ id, name, path });

const rt = (patch: Partial<AiProjectRuntime> = {}): AiProjectRuntime => ({
  running: false,
  url: null,
  sessionCwd: null,
  starting: false,
  lastError: null,
  mcpEnabled: false,
  mcpError: null,
  ...patch,
});

const projects = [
  P('a', '项目A', 'C:/work/a'),
  P('b', '项目B', 'C:/work/b'),
  P('c', '项目C', 'C:/work/c'),
];

test('normalizeCwdKey：斜杠 / 大小写 / 尾斜杠归一', () => {
  assert.equal(normalizeCwdKey('D:\\Work\\Proj\\'), 'd:/work/proj');
  assert.equal(normalizeCwdKey(' D:/Work/Proj/// '), 'd:/work/proj');
  assert.equal(normalizeCwdKey('/home/u/p'), '/home/u/p');
});

test('两个在跑的会话 → 按项目列表顺序列出，当前项目打标', () => {
  const entries = buildAiSessionEntries({
    currentCwd: 'C:/work/a',
    runtimes: {
      'C:/work/a': rt({ running: true, url: 'http://localhost:1/a' }),
      'C:/work/b': rt({ running: true, url: 'http://localhost:2/b' }),
    },
    enabled: { 'C:/work/a': true, 'C:/work/b': true },
    liveCwds: [],
    projects,
  });
  assert.deepEqual(
    entries.map((e) => [e.id, e.name, e.status, e.isCurrent]),
    [
      ['a', '项目A', 'running', true],
      ['b', '项目B', 'running', false],
    ],
  );
  assert.equal(entries[0].cwd, 'C:/work/a');
});

test('启用过但已停止（如 dsh 升级后）→ 列为「已停止」可恢复；停过且未启用的不列出', () => {
  const entries = buildAiSessionEntries({
    currentCwd: 'C:/work/a',
    runtimes: {}, // 升级后 clearRuntimes：没有逐项目运行态
    enabled: { 'C:/work/a': true, 'C:/work/b': true }, // c 没启用（或 stop 后已清）
    liveCwds: [],
    projects,
  });
  assert.deepEqual(
    entries.map((e) => [e.id, e.status]),
    [['a', 'stopped'], ['b', 'stopped']],
  );
});

test('页面重载后只剩后端 liveCwds（没访问过的项目）→ 也算 running', () => {
  const entries = buildAiSessionEntries({
    currentCwd: null,
    runtimes: {},
    enabled: {},
    liveCwds: ['c:/work/b/'], // 大小写/尾斜杠不同也要匹配上
    projects,
  });
  assert.deepEqual(entries.map((e) => [e.id, e.status]), [['b', 'running']]);
});

test('runtimes 已知「没在跑」时不信可能过期的 liveCwds（停止后不留在列表）', () => {
  const entries = buildAiSessionEntries({
    currentCwd: 'C:/work/b',
    runtimes: { 'C:/work/b': rt({ running: false }) },
    enabled: {}, // stop() 后 aiOn 被清
    liveCwds: ['C:/work/b'], // 还没刷新的旧 liveCwds
    projects,
  });
  assert.deepEqual(entries, []);
});

test('状态优先级：starting > running > error > stopped；启动失败也列出', () => {
  const entries = buildAiSessionEntries({
    currentCwd: 'C:/work/c',
    runtimes: {
      'C:/work/a': rt({ running: true, starting: true, url: 'http://localhost:1/a' }),
      'C:/work/b': rt({ lastError: { code: 'x', summary: 'boom' } as never }),
      'C:/work/c': rt({ running: false }),
    },
    enabled: { 'C:/work/a': true, 'C:/work/b': true, 'C:/work/c': true },
    liveCwds: [],
    projects,
  });
  assert.deepEqual(
    entries.map((e) => [e.id, e.status, e.isCurrent]),
    [['a', 'starting', false], ['b', 'error', false], ['c', 'stopped', true]],
  );
});

test('项目顺序跟项目列表一致（与左侧栏同一份数据）', () => {
  const entries = buildAiSessionEntries({
    currentCwd: null,
    runtimes: {},
    enabled: {},
    liveCwds: ['C:/work/c', 'C:/work/a'],
    projects,
  });
  assert.deepEqual(entries.map((e) => e.id), ['a', 'c']);
});
