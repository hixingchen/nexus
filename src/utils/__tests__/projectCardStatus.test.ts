import { test } from 'node:test';
import assert from 'node:assert/strict';

import { mapAiStatusByProjectId, summarizeProjectRunning } from '../projectCardStatus.ts';

/** 项目卡片状态徽标的数据拼装：运行中（含开机自启）/ AI 开着。 */

test('summarizeProjectRunning：按项目计数，并标出是否含开机自启（source=boot）', () => {
  const map = summarizeProjectRunning([
    { project_id: 'a', source: 'local' },
    { project_id: 'a', source: 'boot' },
    { project_id: 'b', source: 'local' },
    { project_id: 'c' }, // 旧后端缺 source 时按 local 处理，不能算成开机自启
  ]);
  assert.deepEqual(map.get('a'), { count: 2, fromBoot: true });
  assert.deepEqual(map.get('b'), { count: 1, fromBoot: false });
  assert.deepEqual(map.get('c'), { count: 1, fromBoot: false });
  assert.equal(map.get('d'), undefined);
  assert.equal(summarizeProjectRunning([]).size, 0);
});

test('summarizeProjectRunning：只有开机自启启动器的项目 fromBoot=true、count 正确', () => {
  const map = summarizeProjectRunning([
    { project_id: 'p', source: 'boot' },
    { project_id: 'p', source: 'boot' },
  ]);
  assert.deepEqual(map.get('p'), { count: 2, fromBoot: true });
});

test('mapAiStatusByProjectId：按 project id 映射与切换器同源的 AI 状态', () => {
  const map = mapAiStatusByProjectId([
    { id: 'a', status: 'running' },
    { id: 'b', status: 'stopped' },
    { id: 'c', status: 'starting' },
    { id: 'd', status: 'error' },
  ]);
  assert.equal(map.get('a'), 'running');
  assert.equal(map.get('b'), 'stopped');
  assert.equal(map.get('c'), 'starting');
  assert.equal(map.get('d'), 'error');
  assert.equal(map.get('none'), undefined, '没开 AI 的项目不在 map 里（卡片不显示机器人）');
});
