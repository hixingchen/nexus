import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createTrailingDebounce } from '../resizeDebounce.ts';

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

test('连续触发只在最后一次之后执行一次（拖拽期间不逐帧执行）', async () => {
  let calls = 0;
  const d = createTrailingDebounce(() => { calls += 1; }, 30);
  d.run();
  d.run();
  d.run();
  assert.equal(calls, 0, '防抖窗口内不应立即执行');
  await sleep(80);
  assert.equal(calls, 1, '只执行最后一次');
});

test('cancel 之后不再执行（组件卸载时）', async () => {
  let calls = 0;
  const d = createTrailingDebounce(() => { calls += 1; }, 20);
  d.run();
  d.cancel();
  await sleep(60);
  assert.equal(calls, 0);
});

test('间隔大于窗口时分别执行', async () => {
  let calls = 0;
  const d = createTrailingDebounce(() => { calls += 1; }, 10);
  d.run();
  await sleep(40);
  d.run();
  await sleep(40);
  assert.equal(calls, 2);
});
