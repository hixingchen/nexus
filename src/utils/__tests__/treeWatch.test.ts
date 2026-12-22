import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  createTreeWatchRegistry,
  normalizeTreeDirKey,
  type TreeDirsChangedEvent,
} from '../treeWatch.ts';

/**
 * 文件树实时刷新的纯逻辑：监听集合怎么算、事件怎么路由、退订怎么收拾、同步失败怎么办。
 * 真实 notify / Tauri 接线在 Rust 的 tree_watcher 测试与 FileTree 集成层，这里只钉纯规则。
 */

const tick = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

function harness() {
  const calls: string[][] = [];
  const errors: string[] = [];
  let emit: ((event: TreeDirsChangedEvent) => void) | null = null;
  let listenCount = 0;
  let failNext = false;
  const registry = createTreeWatchRegistry({
    setDirs: async (paths) => {
      calls.push(paths);
      if (failNext) {
        failNext = false;
        throw new Error('boom');
      }
    },
    listen: async (handler) => {
      listenCount++;
      emit = handler;
      return () => {};
    },
    onError: (op) => { errors.push(op); },
  });
  return {
    registry,
    calls,
    errors,
    get emit() { return emit; },
    get listenCount() { return listenCount; },
    failNextSetDirs() { failNext = true; },
  };
}

test('normalizeTreeDirKey：分隔符 / 大小写 / 尾斜杠归一（与 Rust 同口径）', () => {
  assert.equal(normalizeTreeDirKey('D:\\Work\\Proj\\src\\'), 'd:/work/proj/src');
  assert.equal(normalizeTreeDirKey('D:/Work/Proj/src'), 'd:/work/proj/src');
});

test('订阅/退订：把已订阅目录并集同步给后端；退订（收起目录）即从集合移除', async () => {
  const h = harness();
  const ua = h.registry.subscribe('D:\\Proj', () => {});
  await tick();
  assert.deepEqual(h.calls[h.calls.length - 1], ['D:\\Proj']);
  assert.equal(h.listenCount, 1, '只在第一次订阅时挂后端事件监听');

  const ub = h.registry.subscribe('D:/Proj/src', () => {});
  await tick();
  assert.deepEqual(h.calls[h.calls.length - 1], ['D:\\Proj', 'D:/Proj/src']);
  assert.equal(h.listenCount, 1);

  ua();
  await tick();
  assert.deepEqual(h.calls[h.calls.length - 1], ['D:/Proj/src'], '收起目录后要把该目录从监听集合移除');

  ub();
  await tick();
  assert.deepEqual(h.calls[h.calls.length - 1], [], '全部收起后停掉后端目录监听');
});

test('事件路由：只回调命中的目录；resync 回调全部；大小写 / 斜杠归一', async () => {
  const h = harness();
  let a = 0;
  let b = 0;
  let c = 0;
  const ua = h.registry.subscribe('D:\\Proj', () => { a++; });
  const ub = h.registry.subscribe('D:\\Proj\\src', () => { b++; });
  const uc = h.registry.subscribe('D:/Other', () => { c++; });
  await tick();
  assert.ok(h.emit, '订阅后应已注册事件监听');

  h.emit({ dirs: [normalizeTreeDirKey('D:/Proj/src')], resync: false });
  assert.deepEqual([a, b, c], [0, 1, 0], '只应回调命中目录的订阅者');

  h.emit({ dirs: ['D:\\Proj'], resync: false });
  assert.deepEqual([a, b, c], [1, 1, 0]);

  h.emit({ dirs: [], resync: true });
  assert.deepEqual([a, b, c], [2, 2, 1], 'resync 时全部刷新（事件过载兜底）');

  ua(); ub(); uc();
  await tick();
});

test('同一目录多个订阅者：事件都回调；只退订一个不停止监听，最后一个退订才移除', async () => {
  const h = harness();
  let n1 = 0;
  let n2 = 0;
  const u1 = h.registry.subscribe('D:/P', () => { n1++; });
  const u2 = h.registry.subscribe('D:\\P\\', () => { n2++; });
  await tick();
  assert.equal(h.registry.size, 1, '同一目录（归一化后）只应有一个后端监听项 / 一次订阅');
  assert.equal(h.listenCount, 1);

  h.emit!({ dirs: ['d:/p'], resync: false });
  assert.deepEqual([n1, n2], [1, 1]);

  u1();
  u1(); // 幂等：重复调用不应把第二个订阅者一起删掉
  await tick();
  assert.equal(h.registry.size, 1);
  assert.equal(h.calls.length, 1, '退订后还有订阅者 → 不需要重新同步后端集合');

  h.emit!({ dirs: ['d:/p'], resync: false });
  assert.deepEqual([n1, n2], [1, 2]);

  u2();
  await tick();
  assert.equal(h.registry.size, 0);
  assert.deepEqual(h.calls[h.calls.length - 1], []);
});

test('后端同步失败：上报错误；下一次集合变化会重试（不把失败当成已同步）', async () => {
  const h = harness();
  h.failNextSetDirs();
  const ua = h.registry.subscribe('D:/P', () => {});
  await tick();
  assert.equal(h.errors.length, 1);
  assert.deepEqual(h.calls[h.calls.length - 1], ['D:/P']);

  const ub = h.registry.subscribe('D:/P/sub', () => {});
  await tick();
  assert.equal(h.errors.length, 1);
  assert.deepEqual(h.calls[h.calls.length - 1], ['D:/P', 'D:/P/sub'], '失败后下次订阅必须重发完整集合');

  ua(); ub();
  await tick();
});
