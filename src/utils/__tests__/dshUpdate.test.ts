import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  DSH_UPDATE_CHECK_TTL_MS,
  dshUpdateVersionToShow,
  formatDshVersion,
  isDshUpdateCheckStale,
} from '../dshUpdate.ts';

test('展示版本号统一补 v，已有的不重复补', () => {
  assert.equal(formatDshVersion('0.1.5-rc.2'), 'v0.1.5-rc.2');
  assert.equal(formatDshVersion('v0.1.5-rc.2'), 'v0.1.5-rc.2');
  assert.equal(formatDshVersion('V1.0.0'), 'V1.0.0');
});

test('有新版本且未跳过时才提示', () => {
  assert.equal(dshUpdateVersionToShow('0.1.5-rc.2', true, null), '0.1.5-rc.2');
  assert.equal(dshUpdateVersionToShow('0.1.5-rc.2', false, null), null, '已是最新不提示');
  assert.equal(dshUpdateVersionToShow(null, true, null), null, '不知道最新版不提示');
  assert.equal(dshUpdateVersionToShow('', true, null), null, '空版本号不提示');
});

test('跳过只对这一版生效：下一版仍提示', () => {
  assert.equal(
    dshUpdateVersionToShow('0.1.5-rc.2', true, '0.1.5-rc.2'),
    null,
    '跳过的版本不再提示',
  );
  assert.equal(
    dshUpdateVersionToShow('0.1.5-rc.3', true, '0.1.5-rc.2'),
    '0.1.5-rc.3',
    '跳过一个版本不能永久静默',
  );
});

test('检查间隔按 TTL 判定，从未查过也算过期', () => {
  const now = 1_000_000_000;
  assert.equal(isDshUpdateCheckStale(null, now), true);
  assert.equal(isDshUpdateCheckStale(0, now), true);
  assert.equal(isDshUpdateCheckStale(now - 1000, now), false, '刚查过不重查');
  assert.equal(
    isDshUpdateCheckStale(now - DSH_UPDATE_CHECK_TTL_MS, now),
    true,
    '到达 TTL 需要重查',
  );
  assert.equal(
    isDshUpdateCheckStale(now + 60_000, now),
    false,
    '时钟回拨时按刚查过处理，不进入重查循环',
  );
});
